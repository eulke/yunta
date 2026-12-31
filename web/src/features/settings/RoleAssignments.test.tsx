// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import type { ConfigCatalog } from "../../protocol/generated";
import { RoleAssignments } from "./RoleAssignments";

afterEach(cleanup);
const inherited: ConfigCatalog = {
  assignments: { reviewer: { agent_profile: "auditor", source: "organization" } },
  agent_profiles: [
    { name: "auditor", provider: "claude", model: "sonnet", fallback: [] },
    { name: "specialist", provider: "codex", model: "gpt-5.3-codex", fallback: [] },
  ],
  commands: [],
  environments: [],
  secrets: [],
  providers: [],
};

function show(catalog: ConfigCatalog, local: Record<string, string> = {}, edit = true) {
  const change = vi.fn();
  const open = vi.fn();
  render(
    <RoleAssignments
      catalog={catalog}
      values={{ assignments: local }}
      personal={false}
      canEdit={edit}
      change={change}
      openProfiles={open}
    />,
  );
  return { change, open };
}

it("changes an inherited role by writing only the project exception", async () => {
  const { change } = show(inherited);
  const control = screen.getByRole<HTMLSelectElement>("combobox", {
    name: "Agent profile for reviewer",
  });
  expect(control.value).toBe("auditor");
  expect(screen.getByText(/Organization/)).toBeTruthy();
  expect(screen.queryByRole("button", { name: /Reset/ })).toBeNull();
  await userEvent.selectOptions(control, "specialist");
  expect(change).toHaveBeenCalledWith({
    op: "set",
    path: ["assignments", "reviewer"],
    value: "specialist",
  });
});

it("restores the inherited choice by deleting just one mapping", async () => {
  const { change } = show(
    { ...inherited, assignments: { reviewer: { agent_profile: "specialist", source: "project" } } },
    { reviewer: "specialist" },
  );
  await userEvent.click(screen.getByRole("button", { name: "Reset reviewer" }));
  expect(change).toHaveBeenCalledWith({ op: "unset", path: ["assignments", "reviewer"] });
});

it("prevents a duplicate or invalid role and accepts a new name without copying a profile", async () => {
  const { change } = show(inherited);
  await userEvent.click(screen.getByRole("button", { name: "Assign role" }));
  const role = screen.getByLabelText("Workflow role");
  const submit = screen.getByRole<HTMLButtonElement>("button", { name: "Add assignment" });
  await userEvent.type(role, "Reviewer");
  expect(submit.disabled).toBe(true);
  await userEvent.clear(role);
  await userEvent.type(role, "reviewer");
  await userEvent.selectOptions(screen.getByLabelText("Agent profile"), "auditor");
  expect(submit.disabled).toBe(true);
  await userEvent.clear(role);
  await userEvent.type(role, "translator");
  await userEvent.click(submit);
  expect(change).toHaveBeenCalledWith({
    op: "set",
    path: ["assignments", "translator"],
    value: "auditor",
  });
});

it("shows a missing target without silently selecting the first available profile", () => {
  show(
    {
      ...inherited,
      assignments: {
        reviewer: { agent_profile: "gone", source: "project", problem: "Profile gone is missing." },
      },
    },
    { reviewer: "gone" },
  );
  expect(screen.getByLabelText<HTMLSelectElement>("Agent profile for reviewer").value).toBe("gone");
  expect(screen.getByText("Profile gone is missing.")).toBeTruthy();
});

it("explains the choice to a viewer without exposing edits", () => {
  show(inherited, {}, false);
  expect(screen.getByText("auditor")).toBeTruthy();
  expect(screen.queryByRole("button")).toBeNull();
  expect(screen.queryByRole("combobox")).toBeNull();
});

it("takes people with an empty catalog to profiles", async () => {
  const { open } = show({ ...inherited, agent_profiles: [], assignments: {} });
  await userEvent.click(screen.getByRole("button", { name: "Open agent profiles" }));
  expect(open).toHaveBeenCalled();
});
