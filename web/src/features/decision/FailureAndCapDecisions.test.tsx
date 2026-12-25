// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import {
  act,
  cleanup,
  fireEvent,
  getDefaultNormalizer,
  render,
  screen,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import fixtureJson from "../../../../crates/testkit/data/live_change_decisions.json";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  DecisionResolveParams,
  DecisionResolveResult,
  DecisionView,
  InitializeResult,
  RunView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import * as queries from "../../protocol/queries";
import { RealtimeProvider, watchWindowFocus } from "../../protocol/queries";
import { statusesOf } from "../models/pickerScript";
import { DecisionDeskPage } from "./DecisionDeskPage";
import { LISTS_OUT_OF_QUOTA, outOfQuota } from "./stoppedFailure";

/** The decisions every screen paints, and the lines a person must be able to read on each. */
interface LiveChangeFixture {
  failure: { view: DecisionView; lines: string[]; after_rebind: string[] };
  cap: { view: DecisionView; lines: string[]; after_grant: string[] };
}
const FIXTURE = fixtureJson as unknown as LiveChangeFixture;

/** Finds `line` as written: drift rows hold two spaces that a collapsing match would lose. */
const AS_WRITTEN = { normalizer: getDefaultNormalizer({ collapseWhitespace: false }) };
const expectLine = (line: string) =>
  expect(screen.getAllByText(line, AS_WRITTEN).length).toBeGreaterThan(0);

interface Daemon {
  /** Successive `decision.get` answers; the last one repeats. */
  reads: DecisionView[];
  /** Changes what `run.get` answers. `null` is a run that does not load. */
  run?: Partial<RunView> | null;
  /** Answers `decision.resolve`, or throws the engine's refusal. */
  resolve?: (params: DecisionResolveParams) => Omit<DecisionResolveResult, "run">;
}

let actorSeq = 0;

function runOf(view: DecisionView, open: boolean, option?: string): RunView {
  return {
    id: view.run,
    base_sha: "abc",
    head_commit: "def",
    workflow: "live",
    revision: open ? 3 : 4,
    status: open ? "waiting" : "running",
    route: { nodes: [] },
    decisions: [
      {
        id: view.id,
        kind: view.kind,
        node: view.node,
        note_count: 0,
        open,
        ...(option ? { resolved_option: option } : {}),
      },
    ],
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
}

/** Renders the decision page against a daemon double and records every call it receives. */
function renderDesk(daemon: Daemon, role: InitializeResult["role"] = "approver") {
  const first = daemon.reads[0];
  if (!first) throw new Error("a daemon double reads at least one decision");
  const init: InitializeResult = {
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role,
    // Drafts live per actor, so each render reads as a person who typed nothing yet.
    actor_id: `alice-${++actorSeq}`,
  };
  const status: DaemonStatusView = {
    version: "0.1.0",
    uptime_secs: 10,
    sandbox_backend: "seatbelt",
    live_runs: 1,
    waiting_runs: 1,
    socket_path: "/tmp/yunta.sock",
  };
  const reads: DecisionView[] = [];
  const resolves: DecisionResolveParams[] = [];
  let resolved: string | undefined;
  vi.spyOn(queries, "useOptionalRealtimeConnectionState").mockReturnValue("connected");
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(init);
  vi.spyOn(yuntaClient, "getOpenedPlaces").mockResolvedValue([]);
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return status as never;
    if (method === "run.get") {
      if (daemon.run === null) throw new YuntaRpcError({ code: "internal", fix: "zq no run" });
      return { ...runOf(first, resolved === undefined, resolved), ...daemon.run } as never;
    }
    if (method === "decision.get") {
      const view = daemon.reads[Math.min(reads.length, daemon.reads.length - 1)] ?? first;
      reads.push(view);
      return (resolved ? { ...view, open: false, resolved_option: resolved } : view) as never;
    }
    if (method === "decision.resolve") {
      const submitted = params as DecisionResolveParams;
      resolves.push(submitted);
      const applied = daemon.resolve?.(submitted) ?? {};
      resolved = submitted.option;
      return { run: runOf(first, false, submitted.option), ...applied } as never;
    }
    if (method === "decision.mark_opened") return { ok: true } as never;
    if (method === "provider.status") return statusesOf() as never;
    if (method === "provider.models") return LISTS_OUT_OF_QUOTA as never;
    return {} as never;
  });

  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const rootRoute = createRootRoute({});
  const decisionRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/runs/$runId/decisions/$decisionId",
    component: function DecisionRoute() {
      const { runId, decisionId } = decisionRoute.useParams();
      return <DecisionDeskPage runId={runId} decisionId={decisionId} search={{}} />;
    },
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([decisionRoute]),
    history: createMemoryHistory({
      initialEntries: [`/runs/${first.run}/decisions/${first.id}`],
    }),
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
    <QueryClientProvider client={qc}>
      <RealtimeProvider wsFactory={fakeWs}>
        <RouterProvider router={router} />
      </RealtimeProvider>
    </QueryClientProvider>,
  );
  return { reads, resolves };
}

async function settle(ms = 50) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

/** Ends one render inside a test that paints several. */
function unmount() {
  cleanup();
  vi.restoreAllMocks();
}

/** Presses the offered option that reads `label` and waits out the confirmation's arm lock. */
async function choose(label: string) {
  fireEvent.click(screen.getByRole("button", { name: new RegExp(`^\\d+\\s*${label}$`) }));
  await settle(CONFIRM_ARM_DELAY_MS + 50);
}

async function sign(label: string) {
  fireEvent.click(screen.getByRole("button", { name: `Sign ${label}` }));
  await settle();
}

async function back() {
  fireEvent.click(screen.getByRole("button", { name: "Back" }));
  await settle();
}

const confirmation = (label: string) =>
  screen.getByRole("region", { name: `Confirm decision: ${label}` });

const noteField = () => screen.getByLabelText("Decision note (optional)") as HTMLTextAreaElement;

const failure = FIXTURE.failure.view;
const cap = FIXTURE.cap.view;
const REBIND = "apply the new runner from here";
const GRANT = "grant this node 7m 30s more";

beforeEach(() => {
  vi.useFakeTimers();
  // The router restores scroll on navigation; jsdom does not scroll.
  window.scrollTo = () => {};
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("failure and cap decisions on the decision page", () => {
  it("paints both live change decisions in the views' words", async () => {
    for (const { view, lines } of [FIXTURE.failure, FIXTURE.cap]) {
      renderDesk({ reads: [view] });
      await settle();
      for (const line of lines) {
        expectLine(line);
      }
      unmount();
    }
  });

  it.each([
    ["which is the title of the page", {}],
    ["under what the run was asked for", { run: { request: "Fix the totals" } }],
    ["when the run does not load", { run: null }],
  ] satisfies [string, Partial<Daemon>][])("says once why a step failed, %s", async (_, daemon) => {
    renderDesk({ reads: [failure], ...daemon });
    await settle();
    const page = document.body.textContent ?? "";
    for (const line of [...failure.question.split("\n"), failure.config_drift?.heading ?? ""]) {
      expect(page.split(line).length - 1, line).toBe(1);
    }
    expect(screen.queryByText("Recovery question")).toBeNull();
  });

  it("says why a step failed when that is one line", async () => {
    const question = "sort could not launch";
    renderDesk({
      reads: [{ ...failure, question, config_drift: null }],
      run: { request: "Fix the totals" },
    });
    await settle();
    expect(screen.getByRole("heading", { name: question })).toBeTruthy();
    expect(screen.getAllByText(question)).toHaveLength(1);
  });

  it("paints a label, a heading and rows it has never seen as the view gives them", async () => {
    renderDesk({
      reads: [
        {
          ...failure,
          menu: failure.menu.map((entry) =>
            entry.option === "rebind" ? { ...entry, label: "zq take the zq runner" } : entry,
          ),
          config_drift: {
            heading: "zq heading the screen never saw:",
            runners: [{ runner: "zq", to: "zq / zq-1" }],
            kept: "zq kept sentence.",
          },
        },
      ],
    });
    await settle();
    expectLine("zq take the zq runner");
    expectLine("zq heading the screen never saw:");
    expectLine("runners.zq  (not in this run) -> zq / zq-1");
    expectLine("zq kept sentence.");
  });

  it("starts a grant's field with the proposal and sends it as the person leaves it", async () => {
    for (const [typed, sent] of [
      [undefined, "7m 30s"],
      [" 10m ", "10m"],
      ["", null],
    ] as const) {
      const { resolves } = renderDesk({ reads: [cap] });
      await settle();
      await choose(GRANT);
      const field = screen.getByLabelText(GRANT) as HTMLTextAreaElement;
      expect(field.value).toBe("7m 30s");
      if (typed !== undefined) {
        fireEvent.change(field, { target: { value: typed } });
      }
      await sign(GRANT);
      expect(resolves.map((p) => [p.option, p.text])).toEqual([["grant", sent]]);
      unmount();
    }
  });

  it("leaves a grant's proposal in the grant's confirmation when the person goes back", async () => {
    const { resolves } = renderDesk({ reads: [cap] });
    await settle();
    await choose(GRANT);
    await back();
    await choose("Stop");
    expect(noteField().value).toBe("");
    await sign("Stop");
    expect(resolves.map((p) => [p.option, p.text])).toEqual([["stop", null]]);
  });

  it("keeps the person's note for the other options while a grant's confirmation opens and closes", async () => {
    renderDesk({ reads: [cap] });
    await settle();
    await choose("Stop");
    fireEvent.change(noteField(), { target: { value: "zq out of time" } });
    await back();
    await choose(GRANT);
    expect((screen.getByLabelText(GRANT) as HTMLTextAreaElement).value).toBe("7m 30s");
    await back();
    await choose("Stop");
    expect(noteField().value).toBe("zq out of time");
  });

  it("shows a refused amount at the field and keeps what the person typed", async () => {
    const words = "zq refused: give a duration such as 10m";
    const { resolves } = renderDesk({
      reads: [cap],
      resolve: () => {
        throw new YuntaRpcError({ code: "invalid", rule: "grant_amount", fix: words });
      },
    });
    await settle();
    await choose(GRANT);
    const field = screen.getByLabelText(GRANT) as HTMLTextAreaElement;
    fireEvent.change(field, { target: { value: "lots" } });
    await sign(GRANT);
    expect(resolves).toHaveLength(1);
    const refusal = within(confirmation(GRANT)).getByText(words);
    expect(screen.getAllByText(words)).toHaveLength(1);
    expect(field.compareDocumentPosition(refusal) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect((screen.getByLabelText(GRANT) as HTMLTextAreaElement).value).toBe("lots");
    expect(screen.getByText("Needs you")).toBeTruthy();
  });

  it("keeps a refused rebind open with the engine's words at the decision", async () => {
    const words = "zq the organization forbids antigravity; ask an administrator";
    renderDesk({
      reads: [failure],
      resolve: () => {
        throw new YuntaRpcError({ code: "refused", rule: "runner_forbidden", fix: words });
      },
    });
    await settle();
    await choose(REBIND);
    await sign(REBIND);
    expect(within(confirmation(REBIND)).getByText(words)).toBeTruthy();
    expect(screen.getByRole("button", { name: `Sign ${REBIND}` })).toBeTruthy();
    expect(screen.getByText("Needs you")).toBeTruthy();
  });

  it("says what the engine applied, not the rows the decision showed", async () => {
    const shown = failure.config_drift?.runners ?? [];
    renderDesk({ reads: [failure], resolve: () => ({ rebound: shown }) });
    await settle();
    await choose(REBIND);
    await sign(REBIND);
    for (const line of FIXTURE.failure.after_rebind) {
      expectLine(line);
    }
    unmount();

    const applied = { runner: "builder", from: "Latest Opus on Claude Code", to: "zq-model on zq" };
    renderDesk({ reads: [failure], resolve: () => ({ rebound: [applied] }) });
    await settle();
    await choose(REBIND);
    await sign(REBIND);
    expectLine("applied runners.builder  Latest Opus on Claude Code -> zq-model on zq");
    for (const line of FIXTURE.failure.after_rebind) {
      expect(screen.queryAllByText(line, AS_WRITTEN)).toHaveLength(0);
    }
    unmount();

    const [granted] = FIXTURE.cap.after_grant;
    renderDesk({ reads: [cap], resolve: () => ({ ...(granted ? { granted } : {}) }) });
    await settle();
    await choose(GRANT);
    await sign(GRANT);
    for (const line of FIXTURE.cap.after_grant) {
      expectLine(line);
    }
  });

  it("reads a withheld rebind's decision once per ask and opens it when the fresh view offers it", async () => {
    const withheld = (reason: string): DecisionView => ({
      ...failure,
      config_drift: null,
      menu: failure.menu.map((entry) =>
        entry.option === "rebind"
          ? { ...entry, offered: false, not_offered_reason: reason }
          : { ...entry, label: null },
      ),
    });
    const { reads } = renderDesk({
      reads: [withheld("zq nothing changed"), withheld("zq still nothing"), failure],
    });
    await settle();
    expect(reads).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: REBIND }));
    await settle(CONFIRM_ARM_DELAY_MS + 50);
    expect(reads).toHaveLength(2);
    expect(screen.getByText(/zq still nothing/)).toBeTruthy();
    expect(screen.queryByRole("region", { name: /Confirm decision/ })).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: REBIND }));
    await settle(CONFIRM_ARM_DELAY_MS + 50);
    expect(reads).toHaveLength(3);
    expect(confirmation(REBIND)).toBeTruthy();
  });

  it("reads an open decision again when the window regains focus and paints the change", async () => {
    watchWindowFocus();
    const before: DecisionView = {
      ...failure,
      config_drift: null,
      menu: failure.menu.map((entry) =>
        entry.option === "rebind" ? { ...entry, offered: false } : { ...entry, label: null },
      ),
    };
    const { reads } = renderDesk({ reads: [before, failure] });
    await settle();
    expect(screen.queryByText(failure.config_drift?.heading ?? "")).toBeNull();

    window.dispatchEvent(new Event("focus"));
    await settle();
    expect(reads).toHaveLength(2);
    for (const line of FIXTURE.failure.lines) {
      expectLine(line);
    }
  });

  it("closes an armed confirmation when a fresh read changes the drift and keeps the typed note", async () => {
    watchWindowFocus();
    const moved: DecisionView = {
      ...failure,
      config_drift: {
        heading: failure.config_drift?.heading ?? "",
        runners: [{ runner: "builder", from: "Latest Opus on Claude Code", to: "zq-2 on zq" }],
      },
    };
    const { reads, resolves } = renderDesk({ reads: [failure, failure, moved] });
    await settle();
    expect(screen.getByText(/Gemini Neon on Antigravity/)).toBeTruthy();
    await choose(REBIND);
    fireEvent.change(noteField(), { target: { value: "zq try the new runner" } });

    window.dispatchEvent(new Event("focus"));
    await settle();
    expect(reads).toHaveLength(2);
    expect(confirmation(REBIND)).toBeTruthy();

    window.dispatchEvent(new Event("focus"));
    await settle();
    expect(reads).toHaveLength(3);
    expect(screen.queryByRole("button", { name: `Sign ${REBIND}` })).toBeNull();
    expectLine("runners.builder  Latest Opus on Claude Code -> zq-2 on zq");
    expect(screen.queryByText(/Gemini Neon on Antigravity/)).toBeNull();

    await choose(REBIND);
    expect(noteField().value).toBe("zq try the new runner");
    expect(resolves).toHaveLength(0);
  });

  it("keeps a refusal at the decision when the read after it withholds the option", async () => {
    const words = "zq nothing to apply: the configuration matches the run";
    const withheld: DecisionView = {
      ...failure,
      config_drift: null,
      menu: failure.menu.map((entry) =>
        entry.option === "rebind"
          ? { ...entry, offered: false, not_offered_reason: "zq nothing changed" }
          : entry,
      ),
    };
    renderDesk({
      reads: [failure, withheld],
      resolve: () => {
        throw new YuntaRpcError({ code: "refused", rule: "rebind_unchanged", fix: words });
      },
    });
    await settle();
    await choose(REBIND);
    await sign(REBIND);
    expect(screen.queryByRole("button", { name: `Sign ${REBIND}` })).toBeNull();
    expect(screen.getByText(words)).toBeTruthy();
    expect(screen.getByText(/zq nothing changed/)).toBeTruthy();
    expect(screen.getByText("Needs you")).toBeTruthy();
  });

  it("names a resolved option by the label the view gives it, and by its id without one", async () => {
    const resolvedWith = (label: string | null): DecisionView => ({
      ...failure,
      open: false,
      resolved_option: "rebind",
      menu: failure.menu.map((entry) => (entry.option === "rebind" ? { ...entry, label } : entry)),
    });
    for (const [label, named] of [
      ["zq rebound onto the zq runner", "zq rebound onto the zq runner"],
      [null, "rebind"],
    ] as const) {
      renderDesk({ reads: [resolvedWith(label)] });
      await settle();
      expect(screen.getByText("Resolved with").textContent).toBe(`Resolved with ${named}`);
      expect(screen.getByText(new RegExp(`^Recorded ${named} for failure`))).toBeTruthy();
      unmount();
    }
  });
});

describe("a failed session on the decision page", () => {
  const stopped = outOfQuota(failure);
  const ASTRA = "GPT 6.3 Astra · Low";

  it("goes on with another model, which the confirmation and the record name", async () => {
    const warning = "review keeps its own models: its reviewers must not share one.";
    const { resolves } = renderDesk({
      reads: [stopped],
      resolve: () => ({
        picked: {
          provider: "codex",
          cli: "codex",
          id: "gpt-6.3-astra",
          name: "GPT 6.3 Astra",
          effort: "low",
        },
        warnings: [warning],
      }),
    });
    await settle();
    expect(screen.getByRole("heading", { name: "Claude Code ran out of quota" })).toBeTruthy();
    expect(screen.getByText(/^The sort step was using Haiku 5.5, and triage/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Continue…" }));
    await settle(CONFIRM_ARM_DELAY_MS + 50);
    const confirm = within(confirmation(`Continue with ${ASTRA}`));
    expect(confirm.getByText(/again with GPT 6.3 Astra · Low/)).toBeTruthy();
    await sign("Continue");
    expect(resolves).toEqual([
      expect.objectContaining({
        option: "retry",
        model: { runner: "triage", provider: "codex", model: "gpt-6.3-astra", effort: "low" },
      }),
    ]);
    expectLine(`Recorded retry with ${ASTRA}`);
    expect(screen.getByText(warning)).toBeTruthy();
  });

  it("retries as it was without naming a model", async () => {
    const { resolves } = renderDesk({ reads: [stopped] });
    await settle();
    fireEvent.click(screen.getByRole("button", { name: /^1\s*Retry/ }));
    await settle(CONFIRM_ARM_DELAY_MS + 50);
    await sign("Retry");
    expect(resolves).toHaveLength(1);
    expect(resolves[0]).not.toHaveProperty("model");
  });

  it("offers no model to a person who may not answer, nor about a step that ran none", async () => {
    renderDesk({ reads: [stopped] }, "viewer");
    await settle();
    expect(screen.queryByRole("button", { name: /^Continue/ })).toBeNull();
    unmount();
    renderDesk({ reads: [{ ...failure, stopped_on: null }] });
    await settle();
    expect(screen.queryByRole("button", { name: /^Continue/ })).toBeNull();
  });
});
