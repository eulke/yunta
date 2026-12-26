// @vitest-environment jsdom
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterContextProvider,
} from "@tanstack/react-router";
import {
  act,
  cleanup,
  fireEvent,
  render as renderAlone,
  screen,
  within,
} from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RunView, SessionView, StandInView, VoiceMessage } from "../../protocol/generated";
import { RunConversation } from "./RunConversation";

const { send, interrupt, frames, voices } = vi.hoisted(() => ({
  frames: [] as VoiceMessage[],
  /** Whether the agents of a test that gives no frame said something. */
  voices: { heard: true },
  send: vi.fn(),
  interrupt: vi.fn(),
}));
vi.mock("../../protocol/queries", () => ({
  useRunMutations: () => ({
    steerSession: { mutateAsync: send },
    interruptSession: { mutate: interrupt, reset: vi.fn() },
  }),
  useVoiceMessages: () =>
    frames.length || !voices.heard
      ? frames
      : [
          { seq: 1, kind: "voice", text: "Checking the API", session_id: "one" },
          { seq: 1, kind: "tool_error", text: "Check browser", session_id: "two" },
          { seq: 2, kind: "tool", text: "Retry (started): submit", session_id: "two" },
        ],
}));

const root = createRootRoute();
const settings = createRoute({ getParentRoute: () => root, path: "/settings/$scope" });
const router = createRouter({
  routeTree: root.addChildren([settings]),
  history: createMemoryHistory({ initialEntries: ["/runs/task"] }),
});
const render = (page: ReactNode) =>
  renderAlone(page, {
    wrapper: ({ children }) => (
      <RouterContextProvider router={router}>{children}</RouterContextProvider>
    ),
  });

const sessions = ["one", "two"].map((id, index) => ({
  id,
  active: true,
  parked: false,
  visit: 1,
  node: `step-${index}`,
  runner: "tester",
  model: "claude-opus-5-6",
  model_name: "Opus 5.6",
  effort: "high",
  cli: "claude",
  provider: "claude",
}));
function panel(active = true) {
  const run = {
    id: "task",
    status: "running",
    sessions: [sessions[0], { ...sessions[1], active }],
  } as RunView;
  return <RunConversation run={run} connected shown canRun showEvents={vi.fn()} />;
}
function choose(id: string) {
  fireEvent.change(screen.getByRole("combobox"), { target: { value: id } });
}
const draft = () => screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Message to agent" });
function write(value: string) {
  fireEvent.change(draft(), { target: { value } });
}
afterEach(() => {
  frames.length = 0;
  voices.heard = true;
  cleanup();
  vi.resetAllMocks();
});
/** A run whose agent has not come yet, or came as the session `one`. */
function starting(came = false, canRun = true) {
  const run = {
    id: "task",
    status: "running",
    sessions: came ? [sessions[0]] : [],
    route: {
      nodes: [
        {
          path: "sort",
          visits: 0,
          seats: [{ role: "tester", runner: "tester", cli: "claude", model: "Opus 5.6 · High" }],
        },
      ],
      stops: [
        { kind: "command", label: "check", mark: "running" },
        { kind: "agent", label: "sort", mark: "ahead", runners: ["tester"] },
        { kind: "agent", label: "fix", mark: "ahead", runners: ["builder"] },
      ],
    },
  } as unknown as RunView;
  return <RunConversation run={run} connected shown canRun={canRun} showEvents={vi.fn()} />;
}

describe("before the first session", () => {
  it("waits for the agent on its way with a box that keeps what is written for it", async () => {
    voices.heard = false;
    send.mockResolvedValue({ ok: true });
    const view = render(starting());
    expect(screen.getByText("Waiting for the first update from this agent.")).toBeTruthy();
    expect(screen.getByText("tester · sort")).toBeTruthy();
    expect(screen.getByText("To sort · tester")).toBeTruthy();
    expect(draft().placeholder).toBe("Message tester…");
    write("Keep the audit log");
    const button = () => screen.getByRole<HTMLButtonElement>("button", { name: "Send" });
    expect(button().disabled).toBe(true);
    draft().focus();

    view.rerender(starting(true));
    expect(document.activeElement).toBe(draft());
    expect(draft().value).toBe("Keep the audit log");
    expect(screen.getByText("To step-0 · tester")).toBeTruthy();
    fireEvent.click(button());
    expect(send).toHaveBeenCalledWith({
      run_id: "task",
      session_id: "one",
      message: "Keep the audit log",
    });
    expect(draft().value).toBe("");
    expect(await screen.findByText(/You · Accepted by Yunta/)).toBeTruthy();
  });

  it("says the exact model before the agent comes and while it works", () => {
    voices.heard = false;
    const view = render(starting());
    expect(screen.getByText("Opus 5.6 · High")).toBeTruthy();
    view.rerender(starting(true));
    expect(screen.getByText("Opus 5.6 · High")).toBeTruthy();
  });

  it("gives no box to a person who may only read", () => {
    voices.heard = false;
    render(starting(false, false));
    expect(screen.getByText("Waiting for the first update from this agent.")).toBeTruthy();
    expect(screen.queryByRole("textbox")).toBeNull();
  });
});

describe("Live conversation", () => {
  it("keeps the next draft through a delayed acknowledgement and a change of recipient", async () => {
    let acknowledge = () => {};
    send.mockImplementation(
      () =>
        new Promise((resolve) => {
          acknowledge = () => resolve({ ok: true });
        }),
    );
    const view = render(panel());
    write("Do not forward");
    choose("two");
    expect(screen.queryByText("Checking the API")).toBeNull();
    expect(screen.getByText("Tool · Failed")).toBeTruthy();
    expect(screen.getByText("Retry · started")).toBeTruthy();
    expect(draft().value).toBe("");
    write("Check the form");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(send).toHaveBeenCalledWith({
      run_id: "task",
      session_id: "two",
      message: "Check the form",
    });
    expect(screen.getByText(/You · Sending/)).toBeTruthy();
    write("Keep this note");
    choose("one");
    await act(async () => acknowledge());
    expect(draft().value).toBe("Do not forward");
    expect(screen.queryByText("Check the form")).toBeNull();
    choose("two");
    expect(screen.getByText(/You · Accepted by Yunta/)).toBeTruthy();
    expect(draft().value).toBe("Keep this note");
    view.rerender(panel(false));
    expect(draft().value).toBe("Keep this note");
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Send" }).disabled).toBe(true);
  });
  it("keeps a refused message in the correct conversation for retry", async () => {
    send.mockResolvedValueOnce({ ok: false, detail: "Delivery refused" });
    render(panel());
    write("Review attempt two");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(await screen.findByText(/You · Not sent/)).toBeTruthy();
    write("New draft");
    send.mockResolvedValueOnce({ ok: true });
    fireEvent.click(screen.getByRole("button", { name: "Retry message" }));
    expect(await screen.findByText(/You · Accepted by Yunta/)).toBeTruthy();
    expect(draft().value).toBe("New draft");
  });
  it("asks before interrupting, keeps the text and refuses stale targets", async () => {
    const view = render(panel());
    choose("two");
    write("Continue later");
    fireEvent.click(screen.getByRole("button", { name: /Interrupt turn/ }));
    expect(interrupt).not.toHaveBeenCalled();
    expect(await screen.findByText("Interrupt this turn?")).toBeTruthy();
    view.rerender(panel(false));
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Interrupt turn" }).disabled).toBe(
      true,
    );
    expect(interrupt).not.toHaveBeenCalled();
  });
});

function call(
  seq: number,
  id: number,
  kind: string,
  command: string,
  result?: string,
): VoiceMessage {
  return {
    run_id: "task",
    session_id: "one",
    turn: 1,
    seq,
    kind,
    text: "Run command",
    tool_call: {
      id,
      name: "Run command",
      command,
      ...(result ? { result, duration_ms: 1420 } : {}),
    },
  };
}

it("updates the right open call in a parallel group and keeps failures visible when folded", () => {
  frames.push(call(1, 1, "tool_started", "test api"));
  const view = render(panel());
  const first = screen.getByText("test api", { selector: "summary *" }).closest("details");
  if (!first) throw Error("Expected a call disclosure");
  const summary = first.querySelector("summary");
  if (!summary) throw Error("Expected a summary");
  fireEvent.click(summary);
  frames.push(
    call(2, 2, "tool_started", "test web"),
    call(3, 2, "tool_error", "test web", "Missing button"),
  );
  view.rerender(panel());
  expect(screen.getByText("2 tools")).toBeTruthy();
  expect(screen.getByText(/1 failed/)).toBeTruthy();
  frames.push(call(4, 1, "tool_finished", "test api", "Passed"));
  view.rerender(panel());
  expect(screen.getAllByText("Run command")).toHaveLength(2);
  expect(first.open).toBe(true);
  expect(first.textContent).toContain("Passed");
  expect(first.textContent).toContain("1.4 s");
  expect(first.textContent).not.toContain("Missing button");
  fireEvent.click(screen.getByText("2 tools"));
  expect(screen.getByText(/1 failed/)).toBeTruthy();
});

it("keeps the operator between calls while the first one finishes", async () => {
  send.mockResolvedValueOnce({ ok: true });
  frames.push(call(1, 1, "tool_started", "test api"));
  const view = render(panel());
  write("Wait for me");
  fireEvent.click(screen.getByRole("button", { name: "Send" }));
  await screen.findByText(/You · Accepted by Yunta/);
  frames.push(
    call(2, 1, "tool_finished", "test api", "Passed"),
    call(3, 3, "tool_started", "test web"),
  );
  view.rerender(panel());
  expect(screen.queryByText("2 tools")).toBeNull();
  const log = screen.getByRole("log").textContent ?? "";
  expect(log.indexOf("test api")).toBeLessThan(log.indexOf("Wait for me"));
  expect(log.indexOf("Wait for me")).toBeLessThan(log.indexOf("test web"));
  expect(screen.getAllByText("Run command")).toHaveLength(2);
});

it("folds a successful batch and keeps separate turns and missing outcomes distinct", () => {
  frames.push(
    call(2, 1, "tool_finished", "test api", "Passed"),
    call(4, 3, "tool_finished", "test ui", "Passed"),
    call(6, 5, "tool_finished", "test db", "Passed"),
    { ...call(7, 1, "tool_incomplete", "test api"), turn: 2 },
  );
  render(panel());
  const batch = screen.getByRole("button", { name: /3 tools/ });
  expect(batch.getAttribute("aria-expanded")).toBe("false");
  expect(screen.getByText("Incomplete")).toBeTruthy();
  expect(screen.getByText("No final status received.")).toBeTruthy();
  fireEvent.click(batch);
  expect(batch.getAttribute("aria-expanded")).toBe("true");
  expect(screen.getAllByText("Run command")).toHaveLength(4);
});

it("keeps a terminal snapshot when a delayed start arrives and separates reused IDs by agent", () => {
  frames.push(call(3, 1, "tool_error", "test api", "Access refused"), {
    ...call(1, 1, "tool_started", "test cache"),
    session_id: "two",
  });
  const view = render(panel());
  frames.push(call(1, 1, "tool_started", "test api"));
  view.rerender(panel());
  expect(screen.getAllByText("Run command")).toHaveLength(1);
  expect(screen.getByText("Failed")).toBeTruthy();
  expect(screen.queryByText("Running")).toBeNull();
  choose("two");
  expect(screen.getByText("Running")).toBeTruthy();
  expect(screen.queryByText("Failed")).toBeNull();
  view.rerender(panel(false));
  expect(screen.getByText("Incomplete")).toBeTruthy();
});

it("shows a file path in the row and retains the complete input inside", () => {
  const args = JSON.stringify({ file_path: "src/usage.rs", offset: 26 });
  frames.push({
    ...call(1, 1, "tool_started", ""),
    tool_call: { id: 1, name: "Read", arguments: args },
  });
  render(panel());
  const row = screen.getByText("src/usage.rs").closest("summary");
  if (!row) throw Error("Missing file action");
  expect(row.textContent).not.toContain("offset");
  fireEvent.click(row);
  expect(screen.getByText(args)).toBeTruthy();
});

/** An answer of `session_id`, by its own model or by `stand_in`. */
const says = (
  seq: number,
  text: string,
  stand_in?: StandInView,
  session_id = "one",
): VoiceMessage => ({
  run_id: "task",
  session_id,
  turn: seq,
  seq,
  kind: "voice",
  text,
  stand_in,
});
const authorOf = (text: string) => screen.getByText(text).previousElementSibling?.textContent;

const HAIKU: StandInView = { model_name: "Haiku 5.5", from: "Opus 5.6", because: "flagged" };
/** What the session `one` says of itself, over what `sessions` says. */
type Facts = Partial<SessionView>;
/** The page of a run whose step `step-0` ran `chain`, each on from the one before. */
function talk(...chain: [Facts, ...Facts[]]) {
  const ids = ["one", "two", "three"];
  const all = chain.map((facts, at) => ({
    ...sessions[0],
    id: ids[at],
    active: at === chain.length - 1,
    ...(at > 0 ? { goes_on_from: ids[at - 1] } : {}),
    ...facts,
  }));
  const run = { id: "task", status: "running", sessions: all } as unknown as RunView;
  return <RunConversation run={run} connected shown canRun showEvents={vi.fn()} />;
}
const FLAGGED = "Opus 5.6 does not take requests flagged as unsafe.";
/** `next` takes over on Codex, as one of the list of the role does. */
const ON_CODEX: Facts = {
  runner: "spare",
  cli: "codex",
  provider: "codex",
  model: "gpt-6.2-sol",
  model_name: "GPT 6.2 Sol",
  took_over: { from: "Opus 5.6", because: "flagged" },
};
const relay = (name: string) => screen.getByRole("button", { name });
/** Where the dashed line runs beside what `element` is of, as the page draws it. */
const lineBeside = (element: HTMLElement) =>
  element.closest<HTMLElement>("[data-line]")?.dataset.line;

// A swap changes no answer written before it, and nothing after it changes who wrote what: not the
// way back to the first model, not the end of the session.
//
// Reached by: `web/src/features/models/relay.ts`, `web/src/features/models/ModelFigure.tsx`
it("keeps the author of each answer, and says who answers now at the head", () => {
  frames.push(
    says(1, "Opus wrote this"),
    says(2, "Haiku wrote this", HAIKU),
    call(3, 3, "tool_finished", "test api"),
    says(4, "And this", HAIKU),
  );
  const theyKeepTheirAuthors = () => {
    expect(authorOf("Opus wrote this")).toBe("tester step-0 · Opus 5.6");
    expect(authorOf("Haiku wrote this")).toBe("tester step-0 · Haiku 5.5");
    expect(authorOf("And this")).toBe("tester step-0 · Haiku 5.5");
  };
  const view = render(talk({ stand_in: { ...HAIKU, effort: "low" } }));
  theyKeepTheirAuthors();
  expect(screen.getByText("· Low").closest(".model-figure")?.textContent).toBe(
    "Opus 5.6 then Haiku 5.5 · Low",
  );
  frames.push(says(5, "Opus is back"));
  view.rerender(talk({ active: false, earlier_stand_ins: [HAIKU] }));
  theyKeepTheirAuthors();
  expect(authorOf("Opus is back")).toBe("tester step-0 · Opus 5.6");
  expect(screen.getByText("Opus 5.6 · High")).toBeTruthy();
});

// Reached by: `web/src/features/models/relay.ts`
describe("a change of model", () => {
  it("is a relay that opens on what happened, and leads to who takes over the next time", () => {
    frames.push(says(1, "Opus wrote this"), says(2, "Haiku wrote this", HAIKU));
    render(talk({ stand_in: HAIKU }));
    const button = relay("Opus 5.6 then Haiku 5.5, flagged request");
    expect(button.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
    fireEvent.click(button);
    expect(button.getAttribute("aria-expanded")).toBe("true");
    const link = screen.getByRole("link", { name: "Choose who takes over" });
    expect(link.closest("p")?.textContent).toBe(
      `${FLAGGED} Claude Code chose Haiku 5.5. Choose who takes over`,
    );
    expect(link.getAttribute("href")).toBe("/settings/project?takes_over_from=tester");
    fireEvent.click(button);
    expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
  });

  it.each<[string, Facts, string]>([
    ["when nobody takes over from the reviewer", { distinct: "model" }, "flagged request"],
    [
      "when the CLI changed for a reason of its own",
      { stand_in: { ...HAIKU, because: "overloaded" } },
      "overloaded",
    ],
  ])("offers no choice %s", (_when, facts, label) => {
    render(talk({ stand_in: HAIKU, ...facts }));
    fireEvent.click(relay(`Opus 5.6 then Haiku 5.5, ${label}`));
    expect(screen.getByText(/Claude Code chose Haiku 5.5\.$/)).toBeTruthy();
    expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
  });

  it("runs a line along everything until the model a person picked is back", async () => {
    send.mockResolvedValue({ ok: true });
    frames.push(says(1, "Opus wrote this"), says(2, "Haiku wrote this", HAIKU));
    const view = render(talk({ stand_in: HAIKU }));
    write("Go on");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await screen.findByText(/You · Accepted by Yunta/);
    frames.push(call(3, 3, "tool_finished", "test api"));
    view.rerender(talk({ stand_in: HAIKU }));
    const swap = () => relay("Opus 5.6 then Haiku 5.5, flagged request");
    expect(lineBeside(screen.getByText("Opus wrote this"))).toBeUndefined();
    expect(lineBeside(swap())).toBe("on");
    expect(lineBeside(screen.getByText("Haiku wrote this"))).toBe("on");
    expect(lineBeside(screen.getByText("Go on"))).toBe("on");
    expect(lineBeside(screen.getByText("test api", { selector: "summary *" }))).toBe("fades");

    frames.push(says(4, "Done", HAIKU), says(5, "Opus is back"));
    view.rerender(talk({ earlier_stand_ins: [HAIKU] }));
    expect(lineBeside(screen.getByText("test api", { selector: "summary *" }))).toBe("on");
    expect(lineBeside(screen.getByText("Done"))).toBe("ends");
    expect(lineBeside(screen.getByText("Opus is back"))).toBeUndefined();
  });

  it("puts what a person says after a change under it, before the other model answers", async () => {
    send.mockResolvedValue({ ok: true });
    frames.push(says(1, "Opus wrote this"));
    render(talk({ stand_in: HAIKU }));
    write("Go on");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await screen.findByText(/You · Accepted by Yunta/);
    const log = screen.getByRole("log").textContent ?? "";
    expect(log.indexOf("flagged request")).toBeGreaterThan(log.indexOf("Opus wrote this"));
    expect(log.indexOf("Go on")).toBeGreaterThan(log.indexOf("flagged request"));
  });

  it("is told once, in the log, and stays as it is while the page is drawn again", () => {
    frames.push(says(1, "Opus wrote this"));
    const view = render(talk({}));
    view.rerender(talk({ stand_in: HAIKU }));
    const button = relay("Opus 5.6 then Haiku 5.5, flagged request");
    expect(screen.getByRole("log").contains(button)).toBe(true);
    expect(button.closest("[data-fresh=true]")).toBeTruthy();
    fireEvent.click(button);
    frames.push(says(2, "Haiku wrote this", HAIKU), says(3, "Opus is back"));
    view.rerender(talk({ earlier_stand_ins: [HAIKU] }));
    // A node that is put there again is read out again, and one that is told elsewhere is told twice.
    expect(relay("Opus 5.6 then Haiku 5.5, flagged request")).toBe(button);
    expect(button.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByText(/chose Haiku 5.5 for this one\./)).toBeTruthy();
    for (const status of screen.queryAllByRole("status")) {
      expect(status.textContent).not.toMatch(/Haiku/);
    }
  });

  it("does not move when it was there before the person came", () => {
    const view = render(talk({ stand_in: HAIKU }));
    frames.push(says(1, "Opus wrote this"), says(2, "Haiku wrote this", HAIKU));
    view.rerender(talk({ stand_in: HAIKU }));
    const button = relay("Opus 5.6 then Haiku 5.5, flagged request");
    expect(button.closest("[data-fresh=true]")).toBeNull();
  });

  it("keeps the end in view as its line makes the conversation longer", () => {
    frames.push(says(1, "Opus wrote this"));
    const view = render(talk({}));
    const log = screen.getByRole("log");
    Object.defineProperty(log, "scrollHeight", { value: 900, configurable: true });
    view.rerender(talk({ stand_in: HAIKU }));
    expect(log.scrollTop).toBe(900);
  });
});

describe("a conversation that another session goes on with", () => {
  const chooser = () => screen.getByRole<HTMLSelectElement>("combobox");
  const names = () =>
    within(chooser())
      .getAllByRole("option")
      .map((option) => option.textContent);

  it("stays one, whose box writes to the session at work and loses nothing", async () => {
    send.mockResolvedValue({ ok: true });
    frames.push(says(1, "Opus wrote this"));
    const view = render(talk({}));
    write("Keep the audit log");
    frames.push(says(1, "Sol wrote this", undefined, "two"));
    view.rerender(talk({}, ON_CODEX));
    expect(names()).toEqual(["tester · step-0 · visit 1 · draft"]);
    expect(screen.getByText("Opus wrote this")).toBeTruthy();
    expect(authorOf("Sol wrote this")).toBe("tester step-0 · GPT 6.2 Sol");
    expect(draft().value).toBe("Keep the audit log");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(send).toHaveBeenCalledWith({
      run_id: "task",
      session_id: "two",
      message: "Keep the audit log",
    });
    await screen.findByText(/You · Accepted by Yunta/);
    const log = screen.getByRole("log").textContent ?? "";
    expect(log.indexOf("Keep the audit log")).toBeGreaterThan(log.indexOf("Sol wrote this"));
  });

  it("says who goes on, with nobody to choose: the person chose already", () => {
    render(talk({}, ON_CODEX));
    fireEvent.click(relay("Opus 5.6 then GPT 6.2 Sol, flagged request"));
    expect(
      screen.getByText(
        `${FLAGGED} tester goes on with GPT 6.2 Sol, which gets the files as they are and a summary.`,
      ),
    ).toBeTruthy();
    expect(screen.queryByRole("link", { name: "Choose who takes over" })).toBeNull();
  });

  it("leads to the list of the role it began with, whoever took over since", () => {
    const sol: StandInView = {
      model_name: "GPT 6.2 Sol",
      from: "GPT 6.3 Astra",
      because: "flagged",
    };
    render(talk({}, { ...ON_CODEX, model_name: "GPT 6.3 Astra", stand_in: sol }));
    fireEvent.click(relay("GPT 6.3 Astra then GPT 6.2 Sol, flagged request"));
    const link = screen.getByRole("link", { name: "Choose who takes over" });
    expect(link.getAttribute("href")).toBe("/settings/project?takes_over_from=tester");
  });

  it("keeps the tools of its sessions apart, and calls none of an ended one running", () => {
    frames.push(call(1, 1, "tool_started", "test api"), {
      ...call(1, 1, "tool_started", "test web"),
      session_id: "two",
    });
    render(talk({}, { model_name: "Opus 5.6" }));
    expect(screen.getAllByText("Run command")).toHaveLength(2);
    expect(screen.queryByText("2 tools")).toBeNull();
    expect(screen.getByText("Incomplete")).toBeTruthy();
    expect(screen.getByText("Running")).toBeTruthy();
  });

  it("tells by the end of its ID only two that read the same", () => {
    const of = (id: string, node: string) => ({ ...sessions[0], id, node });
    const run = {
      id: "task",
      status: "running",
      sessions: [of("01ABCDEF", "build"), of("01UVWXYZ", "build"), of("01GHIJKL", "docs")],
    } as unknown as RunView;
    render(<RunConversation run={run} connected shown canRun showEvents={vi.fn()} />);
    expect(names()).toEqual([
      "tester · build · visit 1 · ABCDEF",
      "tester · build · visit 1 · UVWXYZ",
      "tester · docs · visit 1",
    ]);
  });
});
