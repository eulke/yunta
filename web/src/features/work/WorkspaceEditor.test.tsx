// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { yuntaClient } from "../../protocol/client";
import type { Workspace, WorkspaceSaveParams } from "../../protocol/generated";
import { WorkspaceEditor } from "./WorkspaceEditor";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const consumer: Workspace = { id: "shop", name: "Shop", projects: ["storefront"] };

function editor(initial: Workspace | null) {
  const saved = vi.fn();
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "project.list") return { items: ["api=/repo/api", "web=/repo/web"] } as never;
    if (method === "knowledge.sources") return { sources: [{ source_id: "manual" }] } as never;
    if (method === "workspace.save") {
      return { ...(params as WorkspaceSaveParams).workspace, revision: 10 } as never;
    }
    throw new Error(`Unexpected method ${method}`);
  });
  render(
    <QueryClientProvider client={new QueryClient()}>
      <WorkspaceEditor
        initial={initial}
        catalog={initial ? [consumer, initial] : [consumer]}
        onCancel={vi.fn()}
        onSaved={saved}
      />
    </QueryClientProvider>,
  );
  return { saved, call };
}

function section(name: RegExp) {
  const summary = screen.getByText(name);
  fireEvent.click(summary);
  const details = summary.closest("details");
  if (!details) throw new Error("Missing settings section");
  return within(details);
}

describe("WorkspaceEditor", () => {
  it("saves a workspace with project grants, Slack routing, knowledge, and a published operation", async () => {
    const { saved, call } = editor(null);
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Payment Services" } });
    fireEvent.click(await screen.findByLabelText("api"));
    fireEvent.click(screen.getByLabelText("web"));

    const grants = section(/^Project access/);
    fireEvent.click(grants.getByText("Add grant"));
    fireEvent.change(grants.getByLabelText("Subject"), { target: { value: "alice" } });
    fireEvent.change(grants.getByLabelText(/Slack user ID/), { target: { value: "U01" } });
    fireEvent.change(grants.getByLabelText("Project"), { target: { value: "api" } });
    fireEvent.change(grants.getByLabelText("Access"), { target: { value: "approve" } });

    const channels = section(/^Slack channels/);
    fireEvent.click(channels.getByText("Add channel"));
    fireEvent.change(channels.getByLabelText("Slack team ID"), { target: { value: "T01" } });
    fireEvent.change(channels.getByLabelText("Channel ID"), { target: { value: "C01" } });
    fireEvent.change(channels.getByLabelText("Project"), { target: { value: "web" } });
    fireEvent.click(await section(/^Knowledge/).findByLabelText("manual"));
    expect(call).toHaveBeenCalledWith("knowledge.sources", { project_id: "api" });
    expect(call).toHaveBeenCalledWith("knowledge.sources", { project_id: "web" });

    const operations = section(/^Published operations/);
    fireEvent.click(operations.getByText("Add operation"));
    fireEvent.change(operations.getByLabelText("Operation name"), { target: { value: "refunds" } });
    fireEvent.change(operations.getByLabelText("Project"), { target: { value: "api" } });
    fireEvent.change(operations.getByLabelText("Owner workflow"), {
      target: { value: "approve-refund" },
    });
    fireEvent.click(operations.getByLabelText("shop"));
    fireEvent.click(screen.getByRole("button", { name: "Create workspace" }));
    const workspace = {
      id: "payment-services",
      name: "Payment Services",
      revision: 0,
      projects: ["api", "web"],
      members: [{ subject: "alice", slack_user_id: "U01", project: "api", access: "approve" }],
      channels: [{ team_id: "T01", channel_id: "C01", project: "web" }],
      knowledge: ["manual"],
      operations: [
        { name: "refunds", project: "api", workflow: "approve-refund", consumers: ["shop"] },
      ],
    };
    await waitFor(() => expect(call).toHaveBeenCalledWith("workspace.save", { workspace }));
    expect(saved).toHaveBeenCalledWith({ ...workspace, revision: 10 });
  });

  it("requires reassigning references and writes only the revision the editor opened", async () => {
    const { call } = editor({
      id: "payments",
      name: "Payments",
      projects: ["api", "web"],
      revision: 7,
      channels: [{ team_id: "T01", channel_id: "C01", project: "api" }],
      available_operations: ["private-target"],
    });
    fireEvent.click(await screen.findByLabelText("api"));
    const save = screen.getByRole<HTMLButtonElement>("button", { name: "Save changes" });
    expect(save.disabled).toBe(true);
    expect(screen.getByRole("alert").textContent).toMatch(/removed project/);
    const channels = section(/^Slack channels/);
    fireEvent.change(channels.getByLabelText("Project"), { target: { value: "web" } });
    fireEvent.click(save);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("workspace.save", {
        workspace: {
          id: "payments",
          name: "Payments",
          revision: 7,
          projects: ["web"],
          knowledge: [],
          members: [],
          operations: [],
          channels: [{ team_id: "T01", channel_id: "C01", project: "web" }],
        },
      }),
    );
  });
});
