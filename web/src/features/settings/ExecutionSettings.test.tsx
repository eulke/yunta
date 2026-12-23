// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ConfigCatalog } from "../../protocol/generated";
import { ExecutionSettings, type Group } from "./ExecutionSettings";

vi.mock("../../protocol/queries", () => ({
  useProviders: () => ({ data: [{ id: "claude", available: true }] }),
  useProviderModels: () => ({
    data: [{ provider: "claude", models: ["opus", "sonnet"], supports_auto: true }],
  }),
}));

const runners = {
  builder: { provider: "claude", model: "sonnet", effort: "high", fallback: ["peer", "codex"] },
  peer: { provider: "codex" },
};
const catalog: ConfigCatalog = {
  providers: [
    { id: "claude", cli: "claude", efforts: ["low", "high"] },
    { id: "codex", cli: "codex", efforts: ["medium"] },
    { id: "acp", cli: null, efforts: [] },
  ],
  runners: Object.entries(runners).map(([name, r]) => ({ name, fallback: [], ...r })),
  environments: ["dev"],
  secrets: ["TEST_KEY"],
  commands: ["lint"],
};

function open(group: Group, values: unknown = { runners }) {
  const change = vi.fn();
  render(
    <ExecutionSettings
      group={group}
      canEdit
      values={values}
      effective={null}
      catalog={catalog}
      personal={false}
      change={change}
    />,
  );
  return change;
}
afterEach(cleanup);

describe("Execution settings", () => {
  it("keeps an invalid name in the modal and shares discovered models with the new runner", () => {
    const change = open("runners");
    fireEvent.click(screen.getByRole("button", { name: "Add runner" }));
    const dialog = within(screen.getByRole("dialog"));
    const name = dialog.getByLabelText("Name");
    fireEvent.change(name, { target: { value: "My Runner" } });
    fireEvent.change(dialog.getByLabelText("Provider"), { target: { value: "claude" } });
    const model = dialog.getByLabelText("Model (optional)") as HTMLInputElement;
    expect(Array.from(model.list?.options ?? [], (o) => o.value)).toContain("opus");
    const add = dialog.getByRole("button", { name: "Add to draft" });
    fireEvent.click(add);
    expect(change).not.toHaveBeenCalled();
    expect(name.getAttribute("aria-invalid")).toBe("true");
    fireEvent.change(name, { target: { value: "new-runner" } });
    fireEvent.change(dialog.getByLabelText("Provider"), { target: { value: "acp" } });
    fireEvent.click(add);
    expect(change).toHaveBeenCalledWith({
      op: "set",
      path: ["runners", "new-runner"],
      value: { provider: "acp" },
    });
  });
  it("asks before assigning a model ID to a different provider during creation", () => {
    const change = open("runners");
    fireEvent.click(screen.getByRole("button", { name: "Add runner" }));
    const dialog = within(screen.getByRole("dialog"));
    fireEvent.change(dialog.getByLabelText("Name"), { target: { value: "secondary" } });
    const provider = dialog.getByLabelText("Provider");
    fireEvent.change(provider, { target: { value: "claude" } });
    fireEvent.change(dialog.getByLabelText("Model (optional)"), { target: { value: "sonnet" } });
    fireEvent.change(provider, { target: { value: "codex" } });
    const add = dialog.getByRole("button", { name: "Add to draft" });
    fireEvent.click(add);
    expect(change).not.toHaveBeenCalled();
    fireEvent.click(dialog.getByRole("button", { name: "Keep model ID" }));
    fireEvent.click(add);
    expect(change).toHaveBeenCalledWith({
      op: "set",
      path: ["runners", "secondary"],
      value: { provider: "codex", model: "sonnet" },
    });
  });
  it("preserves spaces in an executable path and separates ACP arguments", () => {
    const change = open("providers", {});
    fireEvent.click(screen.getByRole("button", { name: "Add provider" }));
    const dialog = within(screen.getByRole("dialog"));
    fireEvent.change(dialog.getByLabelText("Name"), { target: { value: "local" } });
    fireEvent.change(dialog.getByLabelText("Launch with"), { target: { value: "acp" } });
    const path = dialog.getByLabelText("ACP executable");
    fireEvent.change(path, { target: { value: "demo --run" } });
    expect(dialog.getByText(/looks like a flag/)).toBeDefined();
    fireEvent.change(path, { target: { value: "/My Tools/demo" } });
    fireEvent.change(dialog.getByLabelText(/Arguments/), { target: { value: "--run\na b" } });
    fireEvent.click(dialog.getByRole("button", { name: "Add to draft" }));
    expect(change).toHaveBeenCalledWith({
      op: "set",
      path: ["providers", "local"],
      value: { acp: ["/My Tools/demo", "--run", "a b"] },
    });
  });
  it("changes provider and resets incompatible choices only after review", () => {
    const change = open("runners");
    fireEvent.click(screen.getByRole("button", { name: /builder/ }));
    const effort = screen.getByLabelText("Reasoning effort") as HTMLSelectElement;
    expect(Array.from(effort.options, (o) => o.value)).toEqual(["", "low", "high"]);
    fireEvent.change(screen.getByLabelText("Provider"), { target: { value: "codex" } });
    expect(change).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Use automatic model" }));
    expect(change).toHaveBeenCalledWith(
      { op: "set", path: ["runners", "builder", "provider"], value: "codex" },
      { op: "unset", path: ["runners", "builder", "effort"] },
      { op: "unset", path: ["runners", "builder", "model"] },
    );
  });
  it("excludes used references and changes priority without sending an empty reference", () => {
    const change = open("runners");
    fireEvent.click(screen.getByRole("button", { name: /builder/ }));
    const add = screen.getByLabelText("Add fallback") as HTMLSelectElement;
    expect(Array.from(add.options, (o) => o.value)).toEqual(["", "claude", "acp"]);
    fireEvent.click(screen.getByRole("button", { name: "Move codex up" }));
    expect(change).toHaveBeenCalledWith({
      op: "set",
      path: ["runners", "builder", "fallback"],
      value: ["codex", "peer"],
    });
  });
  it.each(["echo one\necho two", { cmd: "echo one\necho two", environment: "missing" }])(
    "retains command lines for short and long command definitions",
    (spec) => {
      const change = open("commands", { commands: { lint: spec } });
      fireEvent.click(screen.getByRole("button", { name: /lint/ }));
      const input = screen.getByLabelText("Command") as HTMLTextAreaElement;
      expect(input.value).toBe("echo one\necho two");
      fireEvent.change(input, { target: { value: "echo one\n\necho three" } });
      expect(change).toHaveBeenLastCalledWith({
        op: "set",
        path: typeof spec === "string" ? ["commands", "lint"] : ["commands", "lint", "cmd"],
        value: "echo one\n\necho three",
      });
      if (typeof spec !== "string") {
        expect(screen.getByLabelText("Environment").textContent).toContain("dev");
        expect(screen.getByText(/missing.*unresolved/i)).toBeDefined();
      }
    },
  );
});
