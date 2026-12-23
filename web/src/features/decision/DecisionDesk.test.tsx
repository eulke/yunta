// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CodeDiffViewer } from "../../components/CodeDiffViewer";
import { decisionDraftStore, makeDecisionDraftKey } from "../../lib/drafts";
import { yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  DecisionView,
  InitializeResult,
  TaskItem,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { DecisionBar } from "./DecisionBar";
import { DecisionDeskPage } from "./DecisionDeskPage";
import {
  buildDecisionPlaces,
  findingRelatesToTask,
  isReviewablePlace,
  missingRequiredQuestions,
  taskBudgetRisk,
} from "./DecisionPlaces";
import { OverviewPlace, TaskPlace } from "./DecisionPlaceViews";

it("shows proposed proof commands without a plan or attached files", () => {
  const decision = {
    ...SAMPLE_DECISION,
    plan: undefined,
    proof_files: {},
    base_criteria: [
      {
        criterion_id: "spec:manual:t1",
        task_id: "manual",
        proves: "The manual exists",
        command: "test -f manual",
        base_status: "pending",
        is_guard: false,
        proof_files: [],
      },
    ],
  };
  render(<OverviewPlace decision={decision} onJumpPlace={() => {}} />);
  expect(screen.getByText("test -f manual")).toBeTruthy();
  expect(screen.getByText(/The manual exists/)).toBeTruthy();
});

it("shows the exact request even when a plan is attached", () => {
  const question = "Allow cli-reference to edit checks.rs?\nThe renderer needs an exception.";
  render(
    <OverviewPlace
      decision={{ ...SAMPLE_DECISION, kind: "scope", question }}
      onJumpPlace={() => {}}
    />,
  );
  expect(screen.getByText(/Allow cli-reference/).textContent).toBe(question);
});

it("paints each issue that stopped a launch with the fix the server wrote", () => {
  render(
    <OverviewPlace
      decision={{
        ...SAMPLE_DECISION,
        kind: "failure",
        plan: undefined,
        question: "work could not launch",
        launch_issues: [
          {
            code: "secret_unavailable",
            message: "secret `APP_TOKEN` is not declared on the server",
            fix: "contact a server administrator to declare `secrets.APP_TOKEN`",
          },
        ],
      }}
      onJumpPlace={() => {}}
    />,
  );
  expect(screen.getByText("Launch refused")).toBeTruthy();
  expect(screen.getByText(/secret `APP_TOKEN` is not declared on the server/)).toBeTruthy();
  expect(
    screen.getByText("fix: contact a server administrator to declare `secrets.APP_TOKEN`"),
  ).toBeTruthy();
});

it("estimates unstarted work using only task sessions on the same node", () => {
  const bodies = [
    { kind: "task_started", node: "implement", task: "manual", attempt: 1, base_commit: "base" },
    { kind: "task_started", node: "implement", task: "cli", attempt: 1, base_commit: "base" },
    {
      kind: "session_opened",
      session: "a",
      node: "implement",
      visit: 1,
      model: "auto",
      provider: "claude",
      launch: {
        loads: "run",
        cli_home: "built",
        credential: "login_file",
        read_mode: "private-home",
        upstream_proxy: false,
        ca_bundle: false,
        sandbox: "seatbelt",
      },
    },
    ...["a", "other"].map((session) => ({
      kind: "turn_finished" as const,
      session,
      stop_reason: "end_turn",
      usage: {
        uncached_input: 0,
        cache_write: 0,
        cache_read: 0,
        output: 0,
        weighted_tokens: 573679,
      },
    })),
  ] satisfies import("../../protocol/generated").EventBody[];
  expect(taskBudgetRisk(bodies, "implement", 8, 680267)).toEqual({
    unstarted: 6,
    estimate: 1721037,
  });
  expect(taskBudgetRisk(bodies, "implement", 3, 680267)).toBeNull();
});

afterEach(() => {
  cleanup();
});

const SAMPLE_DECISION: DecisionView = {
  id: "D-001",
  run: "01JTEST000000000000000001",
  kind: "gate",
  node: "approve-plan",
  open: true,
  question: "Approve the plan?",
  menu: [
    {
      option: "approve",
      offered: true,
      recommended: true,
      next_nodes: ["implement"],
      next_task_count: 1,
      note_routing: [
        {
          part: { kind: "change", task: "auth", path: "src/auth.rs" },
          passage: { start: 2, end: 4 },
          target_kind: "task",
          target_name: "auth",
          builder_cannot_edit_proof: false,
        },
      ],
    },
    {
      option: "adjust",
      offered: true,
      recommended: false,
      to_node: "plan",
      next_round: 2,
      max_rounds: 3,
      note_routing: [],
    },
    {
      option: "skip",
      offered: false,
      recommended: false,
      not_offered_reason: "policy requires review",
    },
  ],
  plan: {
    summary: "Harden auth middleware",
    tasks: [
      {
        id: "auth",
        title: "Validate tokens strictly",
        criteria: [{ cmd: "cargo test -p auth", proves: "rejects expired tokens" }],
        scope: ["src/auth.rs"],
        changes: [
          {
            at: "src/auth.rs",
            what: "Add expiry check",
            code: "fn check() {\n  let ok = true;\n  ok\n}",
          },
        ],
      },
    ],
    choices: [{ id: "c1", question: "Hash?", choice: "SHA-256", why: "standard" }],
    out_of_scope: ["OAuth refresh"],
    risks: ["Clock skew"],
  },
  findings: [
    {
      id: "F-1",
      severity: "major",
      summary: "Check leeway",
      location: "task:auth",
      settled: false,
    },
  ],
  notes: [],
  questions: {
    questions: [
      {
        id: "mode",
        text: "Strict mode?",
        type: "choice",
        values: ["strict", "lenient"],
        required: true,
      },
      { id: "speed", text: "Fast path?", type: "bool", required: true, assumes: "true" },
    ],
  },
};

describe("DecisionPlaces", () => {
  it("builds canonical place order and matches findings without substring false positives", () => {
    const places = buildDecisionPlaces(SAMPLE_DECISION);
    expect(places.map((p) => p.id)).toEqual([
      "overview",
      "task:auth",
      "choices",
      "out_of_scope",
      "risks",
      "findings",
      "questions",
    ]);

    const shortTask: TaskItem = { id: "a", title: "Short", criteria: [], scope: ["src/a.rs"] };
    expect(
      findingRelatesToTask(
        { id: "F-2", severity: "minor", summary: "x", location: "task:auth", settled: false },
        shortTask,
      ),
    ).toBe(false);
    expect(
      findingRelatesToTask(
        { id: "F-3", severity: "minor", summary: "x", location: "task:a", settled: false },
        shortTask,
      ),
    ).toBe(true);
  });

  it("enforces required questions while honoring assumes defaults", () => {
    const qs = SAMPLE_DECISION.questions?.questions ?? [];
    expect(missingRequiredQuestions(qs, {}).map((q) => q.id)).toEqual(["mode"]);
    expect(missingRequiredQuestions(qs, { mode: "strict" })).toEqual([]);
  });

  it("counts overview as a reviewable place while excluding notes", () => {
    expect(isReviewablePlace({ id: "overview" })).toBe(true);
    expect(isReviewablePlace({ id: "task:auth" })).toBe(true);
    expect(isReviewablePlace({ id: "notes" })).toBe(false);
  });
});

describe("CodeDiffViewer", () => {
  it("supports Shift+click line-range selection and submits inline notes", () => {
    const onSelectRange = vi.fn();
    const onSubmitNote = vi.fn();
    const part = { kind: "changed_file" as const, path: "src/auth.rs" };
    const lines: Array<[number, string]> = [
      [1, "@@ -1,3 +1,3 @@"],
      [2, " fn check() {"],
      [3, "-  let a = 1;"],
      [4, "+  let a = 2;"],
    ];

    const { rerender } = render(
      <CodeDiffViewer
        path="src/auth.rs"
        lines={lines}
        part={part}
        notes={[]}
        selectedRange={null}
        draftText=""
        canComment
        onSelectRange={onSelectRange}
        onDraftChange={() => {}}
        onSubmitNote={onSubmitNote}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Line 2" }));
    expect(onSelectRange).toHaveBeenCalledWith({ start: 2, end: 2 });

    rerender(
      <CodeDiffViewer
        path="src/auth.rs"
        lines={lines}
        part={part}
        notes={[]}
        selectedRange={{ start: 2, end: 2 }}
        draftText="Tighten check"
        canComment
        onSelectRange={onSelectRange}
        onDraftChange={() => {}}
        onSubmitNote={onSubmitNote}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Line 4" }), { shiftKey: true });
    expect(onSelectRange).toHaveBeenCalledWith({ start: 2, end: 4 });
    onSelectRange.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Extend selection" }));
    fireEvent.click(screen.getByRole("button", { name: "Line 4" }));
    expect(onSelectRange).toHaveBeenCalledWith({ start: 2, end: 4 });
    expect(screen.getByDisplayValue("Tighten check")).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Keep note" }));
    expect(onSubmitNote).toHaveBeenCalledWith(part, { start: 2, end: 2 }, "Tighten check");
  });

  it("immediately displays new file text when switching path and lines without stale tokens", () => {
    const { rerender } = render(
      <CodeDiffViewer
        path="src/alpha.rs"
        lines={[[1, "fn alpha_only() {}"]]}
        part={{ kind: "changed_file", path: "src/alpha.rs" }}
        notes={[]}
        selectedRange={null}
        draftText=""
        canComment={false}
        onSelectRange={() => {}}
        onDraftChange={() => {}}
        onSubmitNote={() => {}}
      />,
    );
    expect(screen.getByText(/alpha_only/)).toBeTruthy();

    rerender(
      <CodeDiffViewer
        path="src/beta.rs"
        lines={[[1, "fn beta_only() {}"]]}
        part={{ kind: "changed_file", path: "src/beta.rs" }}
        notes={[]}
        selectedRange={null}
        draftText=""
        canComment={false}
        onSelectRange={() => {}}
        onDraftChange={() => {}}
        onSubmitNote={() => {}}
      />,
    );
    expect(screen.getByText(/beta_only/)).toBeTruthy();
    expect(screen.queryByText(/alpha_only/)).toBeNull();
  });
});

describe("TaskPlace deep link line activation", () => {
  it("activates the first planned change block when landing on ?place=task:auth&lines=2-3", () => {
    render(
      <TaskPlace
        decision={SAMPLE_DECISION}
        taskId="auth"
        showProof={false}
        onToggleProof={() => {}}
        selectedBlockKey={null}
        selectedRange={{ start: 2, end: 3 }}
        noteDrafts={{}}
        canComment
        savingNote={false}
        onSelectBlockRange={() => {}}
        onDraftChange={() => {}}
        onSubmitNote={() => {}}
        onDeleteNote={() => {}}
        onOpenProofDrawer={() => {}}
      />,
    );
    expect(screen.getByLabelText("Add note on L2–3")).toBeTruthy();
  });

  it("counts backend red base proofs and green guards accurately in OverviewPlace", () => {
    const decisionWithBase: DecisionView = {
      ...SAMPLE_DECISION,
      base_criteria: [
        {
          task_id: "auth",
          criterion_id: "c1",
          command: "cargo test expired",
          proves: "rejects expired token",
          base_status: "red",
          is_guard: false,
          proof_files: [],
        },
        {
          task_id: "auth",
          criterion_id: "c2",
          command: "cargo test signature",
          proves: "rejects tampered signature",
          base_status: "red",
          is_guard: false,
          proof_files: [],
        },
        {
          task_id: "auth",
          criterion_id: "c3",
          command: "cargo test valid",
          proves: "valid token still succeeds",
          base_status: "green",
          is_guard: true,
          proof_files: [],
        },
      ],
    };
    render(<OverviewPlace decision={decisionWithBase} onJumpPlace={() => {}} />);
    expect(screen.getByText("2 failing on base")).toBeTruthy();
    expect(screen.getByText("1 green guards")).toBeTruthy();
  });
});

describe("DecisionBar 2-step confirmation", () => {
  it("keeps private notes in this tab after signing and clears only submitted answers", () => {
    const key = makeDecisionDraftKey("signer", "first", "check");
    const anchor = { place: "diff", lines: "1-2", part: "file", revision: 4 };
    decisionDraftStore.setNoteDraft(key, "file", "Keep this draft", anchor);
    decisionDraftStore.setNoteDraft(key, "proof", "Another unsent note");
    decisionDraftStore.setAnswerText(key, "Ready");
    decisionDraftStore.setQuestionAnswer(key, "signoff", true);
    decisionDraftStore.resolve(key);
    expect(decisionDraftStore.get(key)).toMatchObject({
      anchor,
      noteDrafts: { file: "Keep this draft", proof: "Another unsent note" },
      questionAnswers: {},
      answerText: "",
    });
    expect(
      decisionDraftStore.get(makeDecisionDraftKey("observer", "first", "check")).noteDrafts,
    ).toEqual({});
    decisionDraftStore.clear(key);
    expect(decisionDraftStore.get(key).noteDrafts).toEqual({});
  });
  it("forwards the amount a person typed for a cap grant, and none for the proposal", () => {
    vi.useFakeTimers();
    const onResolve = vi.fn();
    const decision: DecisionView = {
      ...SAMPLE_DECISION,
      kind: "cap",
      menu: [
        {
          option: "grant",
          offered: true,
          recommended: false,
          next_nodes: [],
          note_routing: [],
          settles_findings: {},
        },
      ],
    };
    render(
      <DecisionBar
        decision={decision}
        otherDecisions={0}
        runRevision={7}
        noteCount={0}
        places={[]}
        openedPlaces={[]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={createRef<HTMLDivElement>()}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: /grant/i }));
    act(() => {
      vi.advanceTimersByTime(500);
    });
    const sign = () => screen.getByRole("button", { name: /sign grant/i }) as HTMLButtonElement;
    for (const input of ["", " 10m ", "512MiB"]) {
      fireEvent.change(screen.getByLabelText("Grant"), { target: { value: input } });
      expect(sign().disabled).toBe(false);
      fireEvent.click(sign());
    }
    expect(onResolve.mock.calls).toEqual([
      ["grant", null],
      ["grant", "10m"],
      ["grant", "512MiB"],
    ]);
  });
  it("opens a withheld option asked for again when the fresh view reaches the bar after the read answers", async () => {
    vi.useFakeTimers();
    const rebind = {
      option: "rebind",
      offered: false,
      not_offered_reason: "zq nothing changed",
      recommended: false,
      next_nodes: [],
      note_routing: [],
      settles_findings: {},
    };
    const withheld: DecisionView = { ...SAMPLE_DECISION, kind: "failure", menu: [rebind] };
    const fresh: DecisionView = {
      ...withheld,
      menu: [{ ...rebind, offered: true, not_offered_reason: null }],
      config_drift: { heading: "zq changed:", runners: [{ runner: "builder", to: "zq / zq-1" }] },
    };
    const bar = (decision: DecisionView) => (
      <DecisionBar
        decision={decision}
        otherDecisions={0}
        runRevision={7}
        noteCount={0}
        places={[]}
        openedPlaces={[]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={() => {}}
        onReadAgain={async () => fresh}
        containerRef={createRef<HTMLDivElement>()}
      />
    );
    const { rerender } = render(bar(withheld));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Rebind" }));
    });
    rerender(bar(fresh));
    act(() => {
      vi.advanceTimersByTime(500);
    });
    const sign = screen.getByRole("button", { name: "Sign Rebind" }) as HTMLButtonElement;
    expect(sign.disabled).toBe(false);
  });
  it("enforces >= 400 ms arm lock, unopened ack, revision invalidation, no_session routing warning, and decision-switch reset", () => {
    vi.useFakeTimers();
    const onResolve = vi.fn();
    const decisionWithUnrouted: DecisionView = {
      ...SAMPLE_DECISION,
      menu: SAMPLE_DECISION.menu.map((entry) =>
        entry.option === "approve"
          ? {
              ...entry,
              note_routing: [
                ...(entry.note_routing ?? []),
                {
                  part: { kind: "risks" },
                  target_kind: "no_session",
                  builder_cannot_edit_proof: false,
                },
              ],
            }
          : entry,
      ),
    };
    const places = buildDecisionPlaces(decisionWithUnrouted);
    const barRef = createRef<HTMLDivElement>();

    const { rerender } = render(
      <DecisionBar
        decision={decisionWithUnrouted}
        otherDecisions={2}
        runRevision={7}
        noteCount={1}
        places={places}
        openedPlaces={["overview"]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={barRef}
      />,
    );

    // Withheld option explains why it is unavailable.
    expect(screen.getByText(/policy requires review/i)).toBeTruthy();

    // Click Step 1 approve -> enters Step 2.
    fireEvent.click(screen.getByRole("button", { name: /approve/i }));
    expect(screen.getByText(/The run still needs 2 more decisions/)).toBeTruthy();
    const signBtn = screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement;

    // Backend `target_kind: "no_session"` renders human label + unrouted warning!
    expect(screen.getAllByText(/no active session/i).length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText(/1 note will reach no active session/i)).toBeTruthy();

    // Immediately disabled by >= 400 ms arm lock + unopened places checkbox.
    expect(signBtn.disabled).toBe(true);

    // Check unopened acknowledgment while still under 400 ms -> STILL disabled!
    const ackBox = screen.getByRole("checkbox");
    fireEvent.click(ackBox);
    expect(signBtn.disabled).toBe(true);

    // Advance past 400 ms arm lock -> enabled!
    vi.advanceTimersByTime(450);
    rerender(
      <DecisionBar
        decision={decisionWithUnrouted}
        runRevision={7}
        noteCount={1}
        places={places}
        openedPlaces={["overview"]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={barRef}
      />,
    );
    expect(
      (screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement).disabled,
    ).toBe(false);

    // Bump runRevision while Step 2 is open -> invalidates & disables Sign with real revision!
    rerender(
      <DecisionBar
        decision={decisionWithUnrouted}
        runRevision={8}
        noteCount={1}
        places={places}
        openedPlaces={["overview"]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={barRef}
      />,
    );
    expect(screen.getByRole("alert").textContent).toContain("revision 8");
    expect(
      (screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement).disabled,
    ).toBe(true);

    // Switching to another decision resets Step 2 cleanly back to Step 1!
    rerender(
      <DecisionBar
        decision={{ ...decisionWithUnrouted, id: "D-002" }}
        runRevision={9}
        noteCount={0}
        places={places}
        openedPlaces={["overview"]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={null}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={barRef}
      />,
    );
    expect(screen.queryByRole("button", { name: /sign approve/i })).toBeNull();
    expect(screen.getByRole("button", { name: /approve/i })).toBeTruthy();

    rerender(
      <DecisionBar
        decision={{ ...decisionWithUnrouted, open: false, resolved_option: "approve" }}
        runRevision={10}
        noteCount={0}
        places={places}
        openedPlaces={["overview"]}
        missingQuestions={[]}
        answerText=""
        canResolve
        resolving={false}
        resolveError={new Error("Paused task tree is missing")}
        onAnswerTextChange={() => {}}
        onJumpToQuestions={() => {}}
        onJumpToPlace={() => {}}
        onResolve={onResolve}
        onReadAgain={async () => undefined}
        containerRef={barRef}
      />,
    );
    expect(screen.getByText(/This decision is closed/)).toBeTruthy();
    expect(screen.getByText(/Paused task tree is missing/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: /sign approve/i })).toBeNull();

    vi.useRealTimers();
  });

  it("scrolls deep-linked ?lines= into view on read-only or resolved decisions", () => {
    const scrollSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollSpy;

    render(
      <CodeDiffViewer
        path="src/auth.rs"
        lines={[
          [1, "fn a() {}"],
          [2, "fn b() {}"],
          [3, "fn c() {}"],
        ]}
        part={{ kind: "changed_file", path: "src/auth.rs" }}
        notes={[]}
        selectedRange={{ start: 2, end: 3 }}
        draftText=""
        canComment={false}
        onSelectRange={() => {}}
        onDraftChange={() => {}}
        onSubmitNote={() => {}}
      />,
    );

    expect(scrollSpy).toHaveBeenCalledWith({ block: "center", behavior: "auto" });
  });

  it("keeps an earlier retry deadline when a second place fails with a longer backoff", async () => {
    vi.useFakeTimers();
    try {
      const initOk: InitializeResult = {
        protocol_version: PROTOCOL_VERSION,
        server_version: "0.1.0",
        capabilities: ["web"],
        role: "approver",
        actor_id: "alice",
      };
      const statusOk: DaemonStatusView = {
        version: "0.1.0",
        uptime_secs: 10,
        sandbox_backend: "seatbelt",
        live_runs: 1,
        waiting_runs: 1,
        socket_path: "/tmp/yunta.sock",
      };
      vi.spyOn(yuntaClient, "initialize").mockResolvedValue(initOk);
      vi.spyOn(yuntaClient, "getOpenedPlaces").mockResolvedValue([]);
      const markAttempts: Record<string, number> = {};
      vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
        if (method === "daemon.status") return statusOk as never;
        if (method === "run.get") {
          return {
            id: "01JRUN00000000000000000001",
            base_sha: "abc",
            head_commit: "def",
            workflow: "fragua",
            revision: 3,
            status: "waiting",
            route: { nodes: [] },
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
              tokens: {
                uncached_input: 1,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                weighted_tokens: 1,
              },
            },
          } as never;
        }
        if (method === "decision.get") {
          return {
            ...SAMPLE_DECISION,
            plan: {
              ...SAMPLE_DECISION.plan,
              tasks: [
                ...(SAMPLE_DECISION.plan?.tasks ?? []),
                {
                  id: "api",
                  title: "Add API route",
                  criteria: [],
                  scope: ["src/api.rs"],
                  changes: [],
                },
              ],
            },
          } as never;
        }
        if (method === "decision.mark_opened") {
          const p = params as { place: string };
          markAttempts[p.place] = (markAttempts[p.place] ?? 0) + 1;
          throw new Error("transient network error");
        }
        return {} as never;
      });

      const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
      const rootRoute = createRootRoute({});
      const decisionRoute = createRoute({
        getParentRoute: () => rootRoute,
        path: "/runs/$runId/decisions/$decisionId",
        validateSearch: (raw: Record<string, unknown>) => ({
          ...(typeof raw.place === "string" ? { place: raw.place } : {}),
        }),
        component: function DecisionRouteComp() {
          const { runId, decisionId } = decisionRoute.useParams();
          const search = decisionRoute.useSearch();
          return <DecisionDeskPage runId={runId} decisionId={decisionId} search={search} />;
        },
      });
      const router = createRouter({
        routeTree: rootRoute.addChildren([decisionRoute]),
        history: createMemoryHistory({
          initialEntries: ["/runs/01JRUN00000000000000000001/decisions/D-001?place=task:auth"],
        }),
      });

      const fakeWsFactory = () =>
        ({
          readyState: 1,
          send: () => {},
          close: () => {},
          addEventListener: () => {},
          removeEventListener: () => {},
        }) as unknown as WebSocket;

      render(
        <QueryClientProvider client={qc}>
          <RealtimeProvider wsFactory={fakeWsFactory}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </QueryClientProvider>,
      );

      // Initial failure on task:auth schedules a 2s retry, then fails again -> 4s retry, then fails -> 8s retry.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(100);
      });
      expect(markAttempts["task:auth"]).toBe(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_100);
      });
      expect(markAttempts["task:auth"]).toBe(2);

      // Navigate to task:api; its initial failure schedules a 2s retry while task:auth is waiting on its 4s retry.
      await act(async () => {
        await router.navigate({
          to: "/runs/$runId/decisions/$decisionId",
          params: { runId: "01JRUN00000000000000000001", decisionId: "D-001" },
          search: { place: "task:api" },
        });
        await vi.advanceTimersByTimeAsync(100);
      });
      expect(markAttempts["task:api"]).toBe(1);

      // After 2.1s, task:api MUST retry at its 2s deadline (not pushed back by task:auth's 4s deadline).
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_100);
      });
      expect(markAttempts["task:api"]).toBe(2);

      // At +2.1s (t=6.5s), task:auth completes its 4s retry (3rd attempt).
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2_100);
      });
      expect(markAttempts["task:auth"]).toBe(3);

      // At +8.5s (t=15.0s), task:auth completes its 8s retry (4th total attempt: initial + 2s + 4s + 8s).
      await act(async () => {
        await vi.advanceTimersByTimeAsync(8_500);
      });
      expect(markAttempts["task:auth"]).toBe(4);
    } finally {
      vi.useRealTimers();
    }
  });

  it("shows server operation_inputs read-only in OverviewPlace and DecisionBar confirmation without sending inputs back", () => {
    vi.useFakeTimers();
    try {
      const onResolve = vi.fn();
      const decisionWithInputs: DecisionView = {
        ...SAMPLE_DECISION,
        plan: undefined,
        findings: [],
        questions: undefined,
        operation_inputs: {
          "order-id": 'ORD-42="vip"',
          query: "a=1&b=2\nsecond=line",
          token: "ok\u001b[31mred\u001b[0m\u202eswap",
        },
      };

      const { unmount } = render(
        <OverviewPlace decision={decisionWithInputs} onJumpPlace={() => {}} />,
      );
      const overviewRegion = screen.getByRole("region", { name: "Submitted operation inputs" });
      expect(within(overviewRegion).queryAllByRole("textbox")).toHaveLength(0);
      expect(within(overviewRegion).getByText('ORD-42="vip"')).toBeTruthy();
      expect(within(overviewRegion).getByText(/a=1&b=2/)).toBeTruthy();
      expect(
        within(overviewRegion).getByText("ok\\u001b[31mred\\u001b[0m\\u202eswap"),
      ).toBeTruthy();
      unmount();

      const places = buildDecisionPlaces(decisionWithInputs);
      render(
        <DecisionBar
          decision={decisionWithInputs}
          runRevision={4}
          noteCount={0}
          places={places}
          openedPlaces={["overview"]}
          missingQuestions={[]}
          answerText=""
          canResolve
          resolving={false}
          resolveError={null}
          onAnswerTextChange={() => {}}
          onJumpToQuestions={() => {}}
          onJumpToPlace={() => {}}
          onResolve={onResolve}
          onReadAgain={async () => undefined}
          containerRef={createRef<HTMLDivElement>()}
        />,
      );

      fireEvent.click(screen.getByRole("button", { name: /approve/i }));
      const confirmRegion = screen.getByRole("region", { name: "Submitted operation inputs" });
      expect(within(confirmRegion).getByText('ORD-42="vip"')).toBeTruthy();
      expect(within(confirmRegion).getByText("ok\\u001b[31mred\\u001b[0m\\u202eswap")).toBeTruthy();

      act(() => {
        vi.advanceTimersByTime(500);
      });
      const signBtn = screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement;
      expect(signBtn.disabled).toBe(false);
      fireEvent.click(signBtn);
      expect(onResolve).toHaveBeenCalledTimes(1);
      expect(onResolve).toHaveBeenCalledWith("approve", null);
    } finally {
      vi.useRealTimers();
    }
  });

  it("invalidates signing when operation_inputs change, closes Step 2 when permissions drop, and clears inputs on decision switch", () => {
    vi.useFakeTimers();
    try {
      const onResolve = vi.fn();
      const baseDecision: DecisionView = {
        ...SAMPLE_DECISION,
        plan: undefined,
        findings: [],
        questions: undefined,
        operation_inputs: { amount: "100" },
      };
      const places = buildDecisionPlaces(baseDecision);
      const barRef = createRef<HTMLDivElement>();

      const renderBar = (decision: DecisionView, canResolve = true) => (
        <DecisionBar
          decision={decision}
          runRevision={4}
          noteCount={0}
          places={places}
          openedPlaces={["overview"]}
          missingQuestions={[]}
          answerText=""
          canResolve={canResolve}
          resolving={false}
          resolveError={null}
          onAnswerTextChange={() => {}}
          onJumpToQuestions={() => {}}
          onJumpToPlace={() => {}}
          onResolve={onResolve}
          onReadAgain={async () => undefined}
          containerRef={barRef}
        />
      );

      const { rerender } = render(renderBar(baseDecision, true));
      fireEvent.click(screen.getByRole("button", { name: /approve/i }));
      act(() => {
        vi.advanceTimersByTime(500);
      });
      expect(
        (screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement).disabled,
      ).toBe(false);

      rerender(renderBar({ ...baseDecision, operation_inputs: { amount: "9999" } }, true));
      expect(screen.getByRole("alert").textContent).toContain("Submitted operation inputs changed");
      expect(
        (screen.getByRole("button", { name: /sign approve/i }) as HTMLButtonElement).disabled,
      ).toBe(true);

      rerender(renderBar({ ...baseDecision, operation_inputs: { amount: "9999" } }, false));
      expect(screen.queryByRole("button", { name: /sign approve/i })).toBeNull();
      expect(screen.queryByRole("region", { name: "Submitted operation inputs" })).toBeNull();

      const nextDecision: DecisionView = {
        ...baseDecision,
        id: "D-002",
        operation_inputs: undefined,
      };
      rerender(renderBar(nextDecision, true));
      fireEvent.click(screen.getByRole("button", { name: /approve/i }));
      expect(screen.queryByRole("region", { name: "Submitted operation inputs" })).toBeNull();
      expect(screen.queryByText("9999")).toBeNull();
      expect(onResolve).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
});
