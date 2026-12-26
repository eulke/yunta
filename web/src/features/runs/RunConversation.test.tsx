// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RunView, StandInView, VoiceMessage } from "../../protocol/generated";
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

// A swap changes no answer written before it, and nothing after it changes who wrote what: not the
// way back to the first model, not the end of the session.
//
// Reached by: `web/src/features/models/relay.ts`, `web/src/features/models/ModelInUse.tsx`
it("keeps the author of each answer, and says who answers now at the head", () => {
  const stand_in: StandInView = {
    model_name: "Opus 4.8",
    from: "Fable 5.2",
    because: "flagged",
  };
  frames.push(
    says(1, "Fable wrote this"),
    says(2, "Opus wrote this", stand_in),
    call(3, 3, "tool_finished", "test api"),
    says(4, "And this", stand_in),
  );
  const talk = (active: boolean, model: Partial<RunView["sessions"][number]>) => {
    const session = { ...sessions[0], active, model_name: "Fable 5.2", ...model };
    const run = { id: "task", status: active ? "running" : "finished", sessions: [session] };
    return <RunConversation run={run as RunView} connected shown canRun showEvents={vi.fn()} />;
  };
  const theyKeepTheirAuthors = () => {
    expect(authorOf("Fable wrote this")).toBe("testerstep-0 · Fable 5.2");
    expect(authorOf("Opus wrote this")).toBe("testerstep-0 · Opus 4.8");
    expect(authorOf("And this")).toBe("testerstep-0 · Opus 4.8");
  };
  const whatHappened = () => screen.getAllByText(/Claude Code/).map((line) => line.textContent);
  const flagged = "Fable 5.2 does not take requests flagged as unsafe. Claude Code chose Opus 4.8";

  const view = render(talk(true, { stand_in }));
  theyKeepTheirAuthors();
  expect(whatHappened()).toEqual([`${flagged}.`]);
  expect(screen.getByRole("img", { name: "Fable 5.2 then Opus 4.8" })).toBeTruthy();
  frames.push(says(5, "Fable is back"));
  view.rerender(talk(false, { earlier_stand_ins: [stand_in] }));
  theyKeepTheirAuthors();
  expect(authorOf("Fable is back")).toBe("testerstep-0 · Fable 5.2");
  expect(whatHappened()).toEqual([`${flagged} for this one.`]);
  expect(screen.getByText("Fable 5.2 · High")).toBeTruthy();
  expect(screen.queryByRole("img", { name: /Opus 4.8/ })).toBeNull();
});

// Reached by: `web/src/features/models/relay.ts`
it("says where the next model of a role goes on with the work of a session", () => {
  const goes_on = { goes_on_from: "one", took_over: { from: "Opus 5.6", because: "out_of_quota" } };
  const next = { ...sessions[1], node: "step-0", cli: "codex", model_name: "GPT 6.2 Sol" };
  const run = {
    id: "task",
    status: "running",
    sessions: [
      { ...sessions[0], active: false },
      { ...next, ...goes_on },
    ],
  } as unknown as RunView;
  frames.push(says(1, "Opus wrote this"), says(1, "Sol wrote this", undefined, "two"));
  render(<RunConversation run={run} connected shown canRun showEvents={vi.fn()} />);
  expect(authorOf("Sol wrote this")).toBe("testerstep-0 · GPT 6.2 Sol");
  expect(screen.getByRole("img", { name: "Opus 5.6 then GPT 6.2 Sol · High" })).toBeTruthy();
  const goesOn =
    "Opus 5.6 ran out of quota. tester goes on with GPT 6.2 Sol, which gets the files as they are and a summary.";
  expect(screen.getByText(goesOn)).toBeTruthy();
});
