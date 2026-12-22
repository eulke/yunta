// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { RunView } from "../../protocol/generated";
import { RunConversation } from "./RunConversation";

const { send, interrupt } = vi.hoisted(() => ({ send: vi.fn(), interrupt: vi.fn() }));
vi.mock("../../protocol/queries", () => ({
  useRunMutations: () => ({
    steerSession: { mutateAsync: send },
    interruptSession: { mutate: interrupt, reset: vi.fn() },
  }),
  useVoiceMessages: () => [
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
  cleanup();
  vi.resetAllMocks();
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
