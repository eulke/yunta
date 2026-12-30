// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ConfigCatalog } from "../../protocol/generated";
import { ExecutionSettings, type Group } from "./ExecutionSettings";
import type { Change } from "./useSettingsForm";

const catalog: ConfigCatalog = {
  providers: [
    { id: "claude", cli: "claude", efforts: ["low", "high"] },
    { id: "codex", cli: "codex", efforts: ["medium"] },
    { id: "acp", cli: null, efforts: [] },
  ],
  agent_profiles: [],
  environments: ["dev"],
  secrets: ["TEST_KEY"],
  commands: ["lint"],
};

function List({ group, values, change }: { group: Group; values: unknown; change: Change }) {
  const [expanded, expand] = useState<string>();
  return (
    <ExecutionSettings
      expanded={expanded}
      expand={expand}
      group={group}
      canEdit
      values={values}
      effective={null}
      catalog={catalog}
      personal={false}
      change={change}
    />
  );
}
function open(group: Group, values: unknown) {
  const change = vi.fn();
  render(<List group={group} values={values} change={change} />);
  return change;
}
afterEach(cleanup);

describe("Execution settings", () => {
  it("keeps an invalid name in the modal until it is a good one", () => {
    const change = open("providers", {});
    fireEvent.click(screen.getByRole("button", { name: "Add provider" }));
    const dialog = within(screen.getByRole("dialog"));
    const name = dialog.getByLabelText("Name");
    fireEvent.change(name, { target: { value: "My Provider" } });
    fireEvent.change(dialog.getByLabelText("Launch with"), { target: { value: "claude" } });
    const add = dialog.getByRole("button", { name: "Add to draft" });
    fireEvent.click(add);
    expect(change).not.toHaveBeenCalled();
    expect(name.getAttribute("aria-invalid")).toBe("true");
    fireEvent.change(name, { target: { value: "new-provider" } });
    fireEvent.click(add);
    expect(change).toHaveBeenCalledWith({
      op: "set",
      path: ["providers", "new-provider"],
      value: { cli: "claude" },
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
