// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import fixtureJson from "../../../../crates/testkit/data/live_change_decisions.json";
import { yuntaClient } from "../../protocol/client";
import type {
  DecisionResolveParams,
  DecisionView,
  InitializeResult,
  RunView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { LISTS_OUT_OF_QUOTA, outOfQuota } from "../decision/stoppedFailure";
import { statusesOf } from "../models/pickerScript";
import { CaseDialog } from "./CaseDialog";

const FAILURE = (fixtureJson as unknown as { failure: { view: DecisionView } }).failure.view;

const summary = {
  id: FAILURE.id,
  kind: FAILURE.kind,
  node: FAILURE.node,
  note_count: 0,
  open: true,
};
const RUN = {
  id: FAILURE.run,
  base_sha: "abc",
  workflow: "live",
  revision: 3,
  status: "waiting",
  route: { nodes: [] },
  decisions: [summary],
  delivery: [],
  failures: [{ node: FAILURE.node, visit: 1, kind: "quota", at: 1 }],
  findings: [],
  sessions: [],
  tasks: [],
  trees: [],
  usage: { cache_hit_rate: 0, cap: 100, weighted_tokens: 1 },
} as unknown as RunView;

async function show(decision: DecisionView, role: InitializeResult["role"]) {
  const resolves: DecisionResolveParams[] = [];
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role,
    actor_id: "alice",
  });
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "run.get") return RUN as never;
    if (method === "decision.get") return decision as never;
    if (method === "provider.status") return statusesOf() as never;
    if (method === "provider.models") return LISTS_OUT_OF_QUOTA as never;
    if (method === "decision.resolve") {
      resolves.push(params as DecisionResolveParams);
      return { run: RUN } as never;
    }
    return {} as never;
  });
  const router = createRouter({
    routeTree: createRootRoute({
      component: () => (
        <CaseDialog
          item={{ run: RUN, decision: summary, key: "case" }}
          cases={[]}
          live
          close={() => {}}
          choose={() => {}}
        />
      ),
    }),
    history: createMemoryHistory(),
  });
  const fakeWs = () =>
    ({
      readyState: 1,
      send: () => {},
      close: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
    }) as unknown as WebSocket;
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <RealtimeProvider wsFactory={fakeWs}>
        <RouterProvider router={router} />
      </RealtimeProvider>
    </QueryClientProvider>,
  );
  await screen.findByRole("button", { name: "Back to my work" });
  await act(async () => {});
  return resolves;
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("a failed session in the review of failures", () => {
  it("goes on with another model once its confirmation names it", async () => {
    const resolves = await show(outOfQuota(FAILURE), "approver");
    expect(await screen.findByText("Claude Code ran out of quota")).toBeTruthy();
    fireEvent.click(
      await screen.findByRole("button", { name: /^Continue with GPT 6.3 Astra, Low effort/ }),
    );
    fireEvent.click(await screen.findByRole("radio", { name: /GPT 6.2 Sol/ }));
    fireEvent.click(screen.getByRole("button", { name: "Continue…" }));
    expect(screen.getByText(/^Runs the sort step again with GPT 6.2 Sol/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Continue" }));
    await act(async () => {});
    expect(resolves).toEqual([
      expect.objectContaining({
        option: "retry",
        expected_revision: 3,
        model: expect.objectContaining({ runner: "triage", model: "gpt-6.2-sol" }),
      }),
    ]);
  });

  it("retries as it was without naming a model", async () => {
    const resolves = await show(outOfQuota(FAILURE), "approver");
    fireEvent.click(await screen.findByRole("button", { name: "Retry step…" }));
    fireEvent.click(screen.getByRole("button", { name: "Retry step" }));
    await act(async () => {});
    expect(resolves).toHaveLength(1);
    expect(resolves[0]).not.toHaveProperty("model");
  });

  it("offers no model to a person who may not answer", async () => {
    await show(outOfQuota(FAILURE), "runner");
    expect(await screen.findByText("Claude Code ran out of quota")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Continue/ })).toBeNull();
  });
});
