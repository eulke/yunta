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
import { meterOf } from "../../components/usageCases";
import { shortRunId } from "../../lib/format";
import { ActiveProjectProvider } from "../../lib/project";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  CAP_KINDS,
  type DaemonStatusView,
  type GrantProposalView,
  type InitializeResult,
  PROTOCOL_VERSION,
  RUN_ONLY_CAP_KINDS,
  type RunGrantParams,
  type RunGrantPreviewParams,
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
      { path: "sort", kind: "command", standing: { kind: "failed" }, in_walk: true, visits: 1 },
      { path: "ship", kind: "gate", standing: { kind: "ahead" }, in_walk: true, visits: 0 },
    ],
  },
  decisions: [],
  delivery: [],
  findings: [],
  repeat_visits: { after_failure: 0, sent_back: 0 },
  sessions: [],
  tasks: [],
  trees: [],
  usage: { models: [], steps: [], meter: meterOf("working") },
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

function proposal({ cap, node, text }: RunGrantPreviewParams): GrantProposalView {
  const then = meterOf("no_limit");
  const rises = (amount: string) => ({
    label: `Raise it by ${amount}`,
    line: `${node ?? "The run"} has ${amount} more`,
    then,
  });
  return {
    allowed: 25_000_000,
    amount: "$10",
    cap,
    choices: ["$5", "$10"].map((amount) => ({ amount, ...rises(amount) })),
    ...(node ? { node } : {}),
    used: 25_400_000,
    ...(text ? { written: { kind: "grants", ...rises(text) } } : {}),
  };
}

/** Renders the work page listing `runs` against a daemon whose `run.grant` answers with `grant`. */
function renderWork(
  grant: (params: RunGrantParams) => RunGrantResult,
  runs: RunView[] = [STOPPED_RUN],
  answers: (method: string) => unknown = () => ({}),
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
    if (method === "run.grant_preview") return proposal(params as RunGrantPreviewParams) as never;
    return answers(method) as never;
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

async function openRaise(workflow = "sorting") {
  // The workflow filter lists the same name once several workflows show.
  const row = await screen.findByText(workflow, { selector: "li span" });
  fireEvent.contextMenu(row);
  fireEvent.click(await screen.findByRole("menuitem", { name: "Raise a limit…" }));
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
    expect(screen.queryByRole("region", { name: "Needs you" })).toBeNull();
    const group = screen.getByRole("region", { name: "Waiting for an approver" });
    expect(within(group).getAllByText("Waiting for an approver")).toHaveLength(2);
    expect(screen.queryByText("Decide")).toBeNull();
  });

  it("links directly to the first decision the operator can resolve", async () => {
    renderPending([restricted, { ...restricted, id: "allowed", can_resolve: true }]);
    const link = await screen.findByRole("link", { name: /Review changes|Review decision/ });
    expect(link.getAttribute("href")).toContain("/decisions/allowed");
    const group = screen.getByRole("region", { name: "Needs you" });
    expect(within(group).getByText("Needs you", { selector: "p > span" })).toBeTruthy();
  });

  it("names the step that failed with its visits, and counts what failed in its group", async () => {
    const parts = [{ count: 4, mark: "failed" as const, said: "failed every time" }];
    const sign = { title: "Visited 4 times", total: 4, parts };
    const failure = { ...restricted, node: "sort", kind: "failure" as const, can_resolve: true };
    const task = { id: "one", title: "One" };
    renderWork(() => {
      throw new Error("Unexpected grant");
    }, [
      {
        ...STOPPED_RUN,
        status: "waiting",
        decisions: [failure],
        failures: [{ kind: "command", node: "sort", visit: 4, at: 9, exit_code: 7, sign }],
        route: { nodes: STOPPED_RUN.route.nodes.map((node) => ({ ...node, sign })) },
        tasks: [
          { ...task, state: { kind: "done" } },
          { ...task, id: "two", state: { kind: "failed" } },
        ] as RunView["tasks"],
      },
      {
        ...STOPPED_RUN,
        id: "01JRUN0000000000000000GATE",
        status: "waiting",
        decisions: [{ ...restricted, can_resolve: true }],
      },
    ]);
    const group = await screen.findByRole("region", { name: "Needs you" });
    expect(within(group).getByRole("heading").textContent).toBe("Needs you21 failed");
    const says = within(group).getByText("Step failed").parentElement as HTMLElement;
    expect(says.textContent).toBe("Step failed · sort 4 · Exit 7 · Needs you");
    within(says).getByRole("button", { name: "Visited 4 times: failed every time" });
    within(group).getByRole("button", { name: "1/2 steps done, 1 failed" });
  });

  it("says that checks failed before a step that never started, and gives it no visits", async () => {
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
      stopped_on: { step: "sort", role: "triage", provider: "claude" },
    });
    expect(item?.getAttribute("href")).toBe(`/runs/${STOPPED_RUN.id}`);
  });

  it("says nothing of models when no session of the run stopped", async () => {
    expect(await itemsOf(STOPPED_RUN)).toBeNull();
  });
});

describe("a run that waits for a day on the work page", () => {
  it("stands with the ones that go on, says so, and can be stopped", async () => {
    renderWork(() => {
      throw new Error("Unexpected grant");
    }, [{ ...STOPPED_RUN, status: "held" }]);
    expect(await screen.findByText("Resumes later")).toBeTruthy();
    expect(screen.getByRole("heading", { name: /^Running/ })).toBeTruthy();
    expect(screen.queryByRole("heading", { name: /^Waiting for review/ })).toBeNull();
    fireEvent.contextMenu(screen.getByText(STOPPED_RUN.workflow, { selector: "li span" }));
    expect(await screen.findByRole("menuitem", { name: "Stop" })).toBeTruthy();
  });
});

describe("raising a limit from the work page", () => {
  const raise = (dialog: HTMLElement, name: string) =>
    within(dialog).findByRole("button", { name }) as Promise<HTMLButtonElement>;

  it("offers every limit, a step where a step's can rise, and sends the amount as text", async () => {
    const { grants } = renderWork((asked) => ({
      granted: `granted ${asked.node} 10m more of wall time`,
      run: STOPPED_RUN,
    }));
    const dialog = await openRaise();
    const limit = within(dialog).getByLabelText("Limit");
    expect(options(limit)).toEqual([...CAP_KINDS]);
    expect((limit as HTMLSelectElement).value).toBe("cost");
    expect(within(dialog).queryByLabelText("Step")).toBeNull();

    fireEvent.change(limit, { target: { value: "wall_time" } });
    const step = within(dialog).getByLabelText("Step");
    expect(options(step)).toEqual(["", "sort", "ship"]);
    fireEvent.change(step, { target: { value: "sort" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), {
      target: { value: " 10m " },
    });
    fireEvent.click(await raise(dialog, "Raise it by 10m"));

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(grants).toEqual([
      { run_id: STOPPED_RUN.id, cap: "wall_time", amount: "10m", node: "sort" },
    ]);
    expect(screen.getByText("granted sort 10m more of wall time")).toBeTruthy();
  });

  it("says that a limit is the run's when all its steps share it", async () => {
    renderWork(() => ({ granted: "", run: STOPPED_RUN }));
    const limit = within(await openRaise()).getByLabelText<HTMLSelectElement>("Limit");
    const ofTheRun = [...limit.options].filter(({ text }) => text.endsWith("of the run"));
    expect(ofTheRun.map(({ value }) => value)).toEqual([...RUN_ONLY_CAP_KINDS]);
  });

  it("keeps an empty amount under the caret when a proposal arrives late", async () => {
    renderWork(() => {
      throw new Error("Unexpected grant");
    });
    let release!: () => void;
    const wait = new Promise<void>((resolve) => {
      release = resolve;
    });
    const answer = vi.mocked(yuntaClient.call).getMockImplementation();
    vi.mocked(yuntaClient.call).mockImplementation(async (method, params) => {
      if (method === "run.grant_preview") await wait;
      return answer?.(method, params) as never;
    });
    const dialog = await openRaise();
    const amount = within(dialog).getByLabelText<HTMLInputElement>("Amount to add");
    fireEvent.focus(amount);
    release();
    const choice = await within(dialog).findByRole("button", { name: "$10" });
    expect(amount.value).toBe("");
    expect(
      within(dialog).getByRole<HTMLButtonElement>("button", { name: "Raise the limit" }).disabled,
    ).toBe(true);
    fireEvent.click(choice);
    expect(amount.value).toBe("$10");
  });

  it("starts at the amount the daemon proposes and says what each one leaves", async () => {
    const { grants } = renderWork(() => ({ granted: "granted the run $5 more", run: STOPPED_RUN }));
    const dialog = await openRaise();
    await raise(dialog, "Raise it by $10");
    expect((within(dialog).getByLabelText("Amount to add") as HTMLInputElement).value).toBe("$10");
    expect(within(dialog).getByRole("button", { name: "$10" }).ariaPressed).toBe("true");
    expect(within(dialog).getByText("The run has $10 more")).toBeTruthy();

    fireEvent.click(within(dialog).getByRole("button", { name: "$5" }));
    expect(within(dialog).getByText("The run has $5 more")).toBeTruthy();
    fireEvent.click(await raise(dialog, "Raise it by $5"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(grants).toEqual([{ run_id: STOPPED_RUN.id, cap: "cost", amount: "$5" }]);
  });

  it("gives the keyboard back to the button of the menu that opened it", async () => {
    renderWork(() => ({ granted: "", run: STOPPED_RUN }));
    const menu = await screen.findByRole("button", { name: /Actions for run/ });
    menu.focus();
    fireEvent.keyDown(menu, { key: "Enter" });
    const raiseItem = await screen.findByRole("menuitem", { name: "Raise a limit…" });
    raiseItem.focus();
    fireEvent.click(raiseItem);
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(document.activeElement).toBe(menu));
  });

  it("starts at the limit that stopped the run", async () => {
    renderWork(() => {
      throw new Error("Unexpected grant");
    }, [
      {
        ...STOPPED_RUN,
        limit_reached: {
          title: "sort reached its limit",
          says: "$0.52, over its limit of $0.50 for one session",
          room: { kind: "grant", cap: "session_cost", node: "sort", given: false },
        },
      },
    ]);
    const dialog = await openRaise();
    const chosen = (label: string) =>
      (within(dialog).getByLabelText(label) as HTMLSelectElement).value;
    expect([chosen("Limit"), chosen("Step")]).toEqual(["session_cost", "sort"]);
  });

  it.each([
    ["tokens", "of only tokens", meterOf("tokens")],
    ["cost", "in dollars it may not see", meterOf("hidden")],
    ["cost", "in dollars nobody counts", { ...meterOf("unpriced"), limit: { cost: "25" } }],
    ["visits", "no person set", meterOf("no_limit")],
  ] as const)("starts at the %s of a run whose limit is %s", async (limit, _, meter) => {
    const run = { ...STOPPED_RUN, usage: { models: [], steps: [], meter } };
    renderWork(() => ({ granted: "", run }), [run]);
    const dialog = await openRaise();
    expect((within(dialog).getByLabelText("Limit") as HTMLSelectElement).value).toBe(limit);
  });

  it("names no step for the whole run or for a limit that is the run's alone", async () => {
    const { grants } = renderWork(() => ({
      granted: "granted the run 5 more visits",
      run: STOPPED_RUN,
    }));
    let dialog = await openRaise();
    fireEvent.change(within(dialog).getByLabelText("Limit"), { target: { value: "visits" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), { target: { value: "5" } });
    fireEvent.click(await raise(dialog, "Raise it by 5"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    dialog = await openRaise();
    fireEvent.change(within(dialog).getByLabelText("Limit"), { target: { value: "memory" } });
    fireEvent.change(within(dialog).getByLabelText("Step"), { target: { value: "sort" } });
    fireEvent.change(within(dialog).getByLabelText("Limit"), { target: { value: "tokens" } });
    fireEvent.change(within(dialog).getByLabelText("Amount to add"), {
      target: { value: "20,000" },
    });
    fireEvent.click(await raise(dialog, "Raise it by 20,000"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    expect(grants).toEqual([
      { run_id: STOPPED_RUN.id, cap: "visits", amount: "5" },
      { run_id: STOPPED_RUN.id, cap: "tokens", amount: "20,000" },
    ]);
  });

  it("names the run beside the daemon's sentence until the dialog opens again", async () => {
    const merging: RunView = {
      ...STOPPED_RUN,
      id: "01JRUN00000000000000MERGED",
      workflow: "merging",
    };
    renderWork(
      (asked) => ({
        granted: "granted the run $10 more",
        run: asked.run_id === merging.id ? merging : STOPPED_RUN,
      }),
      [STOPPED_RUN, merging],
    );
    const dialog = await openRaise("merging");
    fireEvent.click(await raise(dialog, "Raise it by $10"));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    const status = screen.getByRole("status");
    expect(within(status).getByText("granted the run $10 more")).toBeTruthy();
    expect(within(status).getByText(shortRunId(merging.id))).toBeTruthy();
    expect(within(status).queryByText(shortRunId(STOPPED_RUN.id))).toBeNull();

    fireEvent.click(within(await openRaise("merging")).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.queryByText("granted the run $10 more")).toBeNull();
  });

  it("says why an amount cannot be read, and keeps what the person typed", async () => {
    const reason = "zq `lots` is not a duration; give a duration such as 10m";
    renderWork(() => {
      throw new Error("Unexpected grant");
    });
    const answered = vi.mocked(yuntaClient.call).getMockImplementation();
    vi.mocked(yuntaClient.call).mockImplementation(async (method, params) => {
      const text = method === "run.grant_preview" && (params as RunGrantPreviewParams).text;
      return text === "lots"
        ? ({
            ...proposal(params as RunGrantPreviewParams),
            written: { kind: "refused", reason },
          } as never)
        : (answered?.(method, params) as never);
    });
    const dialog = await openRaise();
    fireEvent.change(within(dialog).getByLabelText("Limit"), { target: { value: "wall_time" } });
    const amount = within(dialog).getByLabelText("Amount to add") as HTMLInputElement;
    fireEvent.change(amount, { target: { value: "lots" } });

    const refusal = await within(dialog).findByText(reason);
    expect(amount.compareDocumentPosition(refusal) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(amount.value).toBe("lots");
    expect(amount.ariaInvalid ?? amount.getAttribute("aria-invalid")).toBe("true");
    const button = within(dialog).getByRole("button", { name: "Raise the limit" });
    expect((button as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows a refused grant in the dialog and keeps it open", async () => {
    const words = "zq the run went on by itself; stop it first";
    renderWork(() => {
      throw new YuntaRpcError({ code: "invalid", rule: "grant_amount", problem: words });
    });
    const dialog = await openRaise();
    fireEvent.click(await raise(dialog, "Raise it by $10"));
    expect(await within(dialog).findByText(words)).toBeTruthy();
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});

describe("what each run used, on the work page", () => {
  const none = () => {
    throw new Error("Unexpected grant");
  };

  it("draws a meter for a run and leaves the tokens out of its line of facts", async () => {
    renderWork(none);
    const meter = await screen.findByRole("meter", { name: "Used" });
    expect(meter.getAttribute("aria-valuetext")).toBe(meterOf("working").reader);
    expect(meter.closest("li")?.textContent).toContain("$11.14 of $25");
    expect(screen.queryByText(/tokens/)).toBeNull();
  });

  it("says who reached a limit instead of a failed step", async () => {
    const decision = {
      id: "limit",
      node: "sort",
      kind: "cap" as const,
      open: true,
      note_count: 0,
      can_resolve: true,
      limit_reached: {
        title: "The run reached its limit",
        says: "$26.45, over the run's limit of $25",
        room: { kind: "grant" as const, cap: "cost" as const, given: false },
      },
    };
    renderWork(none, [
      {
        ...STOPPED_RUN,
        status: "waiting",
        decisions: [decision],
        failures: [{ kind: "cap", visit: 1, node: "sort", at: 4 }],
        usage: { ...STOPPED_RUN.usage, meter: meterOf("passed") },
      },
    ]);
    const says = await screen.findByText(/The run reached its limit/);
    expect(says.textContent).toBe("Needs you · The run reached its limit");
    expect(screen.getByRole("link", { name: "Review limit" })).toBeTruthy();
    expect(screen.queryByText("Step failed")).toBeNull();
  });
});
