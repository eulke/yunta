// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { shortRunId } from "../../lib/format";
import { ActiveProjectProvider } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  CAP_KINDS,
  type DaemonStatusView,
  type InitializeResult,
  PROTOCOL_VERSION,
  type RunGrantParams,
  type RunGrantResult,
  type RunView,
} from "../../protocol/generated";
import * as queries from "../../protocol/queries";
import { WorkPage } from "./WorkPage";

const STOPPED_RUN: RunView = {
  id: "01JRUN0000000000000000STOP",
  base_sha: "abc",
  head_commit: "def",
  workflow: "sorting",
  revision: 5,
  status: "stopped",
  route: {
    nodes: [
      { path: "sort", kind: "command", status: "failed", in_walk: true, visits: 1 },
      { path: "ship", kind: "gate", status: "pending", in_walk: true, visits: 0 },
    ],
  },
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
};

beforeAll(() => {
  // Radix menus measure their content; jsdom has no ResizeObserver.
  if (typeof globalThis.ResizeObserver === "undefined") {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
  }
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

/** Renders the work page listing `runs` against a daemon whose `run.grant` answers with `grant`. */
function renderWork(
  grant: (params: RunGrantParams) => RunGrantResult,
  runs: RunView[] = [STOPPED_RUN],
) {
  const init: InitializeResult = {
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role: "admin",
    actor_id: "alice",
  };
  const status: DaemonStatusView = {
    version: "0.1.0",
    uptime_secs: 10,
    sandbox_backend: "seatbelt",
    live_runs: 0,
    waiting_runs: 0,
    socket_path: "/tmp/yunta.sock",
  };
  const grants: RunGrantParams[] = [];
  vi.spyOn(queries, "useOptionalRealtimeConnectionState").mockReturnValue("connected");
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(init);
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return status as never;
    if (method === "policy.status") return { policy: {} } as never;
    if (method === "provider.status") return [] as never;
    if (method === "run.list") return { items: runs } as never;
    if (method === "run.grant") {
      const asked = params as RunGrantParams;
      grants.push(asked);
      return grant(asked) as never;
    }
    return {} as never;
  });

  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({});
  const workRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/work",
    component: () => <WorkPage search={{}} />,
  });
  const runRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId",
    component: () => null,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([workRoute, runRoute]),
    history: createMemoryHistory({ initialEntries: ["/work"] }),
  });
  render(
    <QueryClientProvider client={qc}>
      <ActiveProjectProvider>
        <RouterProvider router={router} />
      </ActiveProjectProvider>
    </QueryClientProvider>,
  );
  return { grants };
}

/** Opens the grant dialog from the context menu of the run whose workflow is `workflow`. */
async function openGrant(workflow = "sorting") {
  // The workflow filter lists the same name once several workflows show.
  const row = await screen.findByText(workflow, { selector: "li span" });
  fireEvent.contextMenu(row);
  fireEvent.click(await screen.findByRole("menuitem", { name: "Grant cap…" }));
  return screen.findByRole("dialog");
}

const options = (select: HTMLElement) =>
  within(select)
    .getAllByRole("option")
    .map((option) => (option as HTMLOptionElement).value);

describe("Work decisions", () => {
  const restricted = {
    id: "private",
    node: "review",
    open: true,
    note_count: 0,
    kind: "gate" as const,
    can_resolve: false,
  };
  const renderPending = (decisions: RunView["decisions"]) =>
    renderWork(() => {
      throw new Error("Unexpected grant");
    }, [{ ...STOPPED_RUN, status: "waiting", decisions }]);
  it("links to a read-only review without asking the reader to act", async () => {
    renderPending([restricted]);
    expect(await screen.findByRole("link", { name: "View decision" })).toBeTruthy();
    expect(screen.queryByText("Needs you")).toBeNull();
    expect(screen.queryByText("Decide")).toBeNull();
  });

  it("links directly to the first decision the operator can resolve", async () => {
    renderPending([restricted, { ...restricted, id: "allowed", can_resolve: true }]);
    const link = await screen.findByRole("link", { name: /Review changes|Review decision/ });
    expect(link.getAttribute("href")).toContain("/decisions/allowed");
    expect(screen.getByText("Needs you")).toBeTruthy();
  });

  it("says that checks failed before a step that never started, and gives it no attempt", async () => {
    const checks = { ...restricted, id: "checks", node: "ship", about_the_checks: true };
    renderPending([{ ...checks, kind: "failure" }]);
    const says = await screen.findByText("Checks failed before ship");
    expect(says.parentElement?.textContent).toBe(
      "Checks failed before ship · Waiting for an approver",
    );
  });
});

describe("the menu of a stopped run on the work page", () => {
  const itemsOf = async (run: RunView) => {
    renderWork(() => {
      throw new Error("Unexpected grant");
    }, [run]);
    fireEvent.contextMenu(await screen.findByText(run.workflow, { selector: "li span" }));
    await screen.findByRole("menuitem", { name: "Resume" });
    return screen.queryByRole("menuitem", { name: "Go on with another model…" });
  };

  it("goes to the run when a session of it can go on with another model", async () => {
    const item = await itemsOf({
      ...STOPPED_RUN,
      stopped_on: { step: "sort", runner: "triage", provider: "claude" },
    });
    expect(item?.getAttribute("href")).toBe(`/runs/${STOPPED_RUN.id}`);
  });

  it("says nothing of models when no session of the run stopped", async () => {
    expect(await itemsOf(STOPPED_RUN)).toBeNull();
  });
});

describe("the grant dialog on the work page", () => {
  it("offers every cap, a node of the run where a node's cap can rise, and sends the amount as text", async () => {
    const { grants } = renderWork((asked) => ({
      granted: `granted node ${asked.node} 10m more of wall time`,
      run: STOPPED_RUN,
    }));
    const dialog = await openGrant();
    const cap = within(dialog).getByLabelText("Cap");
    expect(options(cap)).toEqual([...CAP_KINDS]);
    expect((cap as HTMLSelectElement).value).toBe("tokens");
    expect(within(dialog).queryByLabelText("Node")).toBeNull();
    const amount = within(dialog).getByLabelText("Amount to add") as HTMLInputElement;
    expect(amount.value).toBe("");
    const grant = within(dialog).getByRole("button", { name: "Grant cap" }) as HTMLButtonElement;
    expect(grant.disabled).toBe(true);

    fireEvent.change(cap, { target: { value: "wall_time" } });
    const node = within(dialog).getByLabelText("Node");
    expect(options(node)).toEqual(["", "sort", "ship"]);
    fireEvent.change(node, { target: { value: "sort" } });
    fireEvent.change(amount, { target: { value: " 10m " } });
    fireEvent.click(grant);

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(grants).toEqual([
      { run_id: STOPPED_RUN.id, cap: "wall_time", amount: "10m", node: "sort" },
    ]);
    expect(screen.getByText("granted node sort 10m more of wall time")).toBeTruthy();
  });

  it("names no node for the whole run or for a cap that is the run's alone", async () => {
    const { grants } = renderWork(() => ({
      granted: "granted the run 5 more node visits",
      run: STOPPED_RUN,
    }));
    let dialog = await openGrant();
    fireEvent.change(within(dialog).getByLabelText("Cap"), { target: { value: "visits" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), { target: { value: "5" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add 5 visits" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    dialog = await openGrant();
    fireEvent.change(within(dialog).getByLabelText("Cap"), { target: { value: "memory" } });
    fireEvent.change(within(dialog).getByLabelText("Node"), { target: { value: "sort" } });
    fireEvent.change(within(dialog).getByLabelText("Cap"), { target: { value: "tokens" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), {
      target: { value: "20,000" },
    });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add 20,000 weighted tokens" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    expect(grants).toEqual([
      { run_id: STOPPED_RUN.id, cap: "visits", amount: "5" },
      { run_id: STOPPED_RUN.id, cap: "tokens", amount: "20,000" },
    ]);
  });

  it("names the run beside the engine's sentence until the dialog opens again", async () => {
    const merging: RunView = {
      ...STOPPED_RUN,
      id: "01JRUN00000000000000MERGED",
      workflow: "merging",
    };
    renderWork(
      (asked) => ({
        granted: "granted the run 5 more node visits",
        run: asked.run_id === merging.id ? merging : STOPPED_RUN,
      }),
      [STOPPED_RUN, merging],
    );
    const dialog = await openGrant("merging");
    fireEvent.change(within(dialog).getByLabelText("Cap"), { target: { value: "visits" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), { target: { value: "5" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add 5 visits" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    const status = screen.getByRole("status");
    expect(within(status).getByText("granted the run 5 more node visits")).toBeTruthy();
    expect(within(status).getByText(shortRunId(merging.id))).toBeTruthy();
    expect(within(status).queryByText(shortRunId(STOPPED_RUN.id))).toBeNull();

    fireEvent.click(within(await openGrant("merging")).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.queryByText("granted the run 5 more node visits")).toBeNull();
  });

  it("shows the engine's refusal at the amount and keeps what the person typed", async () => {
    const words = "zq `lots` is not a duration; give a duration such as 10m";
    renderWork(() => {
      throw new YuntaRpcError({ code: "invalid", rule: "grant_amount", fix: words });
    });
    const dialog = await openGrant();
    fireEvent.change(within(dialog).getByLabelText("Cap"), { target: { value: "wall_time" } });
    const amount = within(dialog).getByLabelText("Amount to add") as HTMLInputElement;
    fireEvent.change(amount, { target: { value: "lots" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Add lots" }));

    const refusal = await within(dialog).findByText(words);
    expect(amount.compareDocumentPosition(refusal) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(amount.value).toBe("lots");
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});
