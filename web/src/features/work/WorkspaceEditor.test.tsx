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
    if (method === "workspace.enabled") return true as never;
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
  it("saves a workspace with project grants, knowledge, and a published operation", async () => {
    const { saved, call } = editor(null);
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Payment Services" } });
    fireEvent.click(await screen.findByLabelText("api"));
    fireEvent.click(screen.getByLabelText("web"));

    const grants = section(/^Project access/);
    fireEvent.click(grants.getByText("Add grant"));
    fireEvent.change(grants.getByLabelText("Subject"), { target: { value: "alice" } });
    fireEvent.change(grants.getByLabelText("Project"), { target: { value: "api" } });
    fireEvent.change(grants.getByLabelText("Access"), { target: { value: "approve" } });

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
      members: [{ subject: "alice", project: "api", access: "approve" }],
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
      members: [{ subject: "alice", project: "api", access: "run" }],
      available_operations: ["private-target"],
    });
    fireEvent.click(await screen.findByLabelText("api"));
    const save = screen.getByRole<HTMLButtonElement>("button", { name: "Save changes" });
    expect(save.disabled).toBe(true);
    expect(screen.getByRole("alert").textContent).toMatch(/removed project/);
    fireEvent.change(section(/^Project access/).getByLabelText("Project"), {
      target: { value: "web" },
    });
    fireEvent.click(save);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("workspace.save", {
        workspace: {
          id: "payments",
          name: "Payments",
          revision: 7,
          projects: ["web"],
          knowledge: [],
          members: [{ subject: "alice", project: "web", access: "run" }],
          operations: [],
        },
      }),
    );
  });

  it("links organization, administrators, team/group grants, operation contracts, and automations with conditions", async () => {
    const saved = vi.fn();
    const sameOrgConsumer: Workspace = {
      id: "shop",
      name: "Shop",
      organization: "acme",
      projects: ["web"],
    };
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "project.list") return { items: ["api=/repo/api", "web=/repo/web"] } as never;
      if (method === "workspace.enabled") return true as never;
      if (method === "organization.list") {
        return {
          can_manage: true,
          can_create: true,
          managed_ids: ["acme"],
          items: [
            {
              id: "acme",
              name: "Acme",
              revision: 1,
              owners: ["alice"],
              projects: ["api", "web"],
            },
          ],
        } as never;
      }
      if (method === "team.list") {
        return {
          can_manage: true,
          items: [
            {
              id: "payments",
              name: "Payments",
              revision: 1,
              organization: "acme",
              members: ["bob"],
              projects: ["api"],
            },
          ],
        } as never;
      }
      if (method === "workspace.save") {
        return { ...(params as WorkspaceSaveParams).workspace, revision: 2 } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <WorkspaceEditor
          initial={null}
          catalog={[sameOrgConsumer]}
          onCancel={vi.fn()}
          onSaved={saved}
        />
      </QueryClientProvider>,
    );

    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Billing" } });
    fireEvent.change(await screen.findByLabelText("Organization (optional)"), {
      target: { value: "acme" },
    });
    fireEvent.click(await screen.findByLabelText("api"));

    const admins = section(/^Workspace administrators/);
    fireEvent.change(admins.getByLabelText("Delegated administrators"), {
      target: { value: "carol" },
    });
    fireEvent.click(admins.getByRole("button", { name: "Add admin" }));

    const grants = section(/^Project access/);
    fireEvent.click(grants.getByText("Add grant"));
    fireEvent.change(grants.getByLabelText("Subject"), { target: { value: "team:payments" } });
    fireEvent.change(grants.getByLabelText("Project"), { target: { value: "api" } });
    fireEvent.change(grants.getByLabelText("Access"), { target: { value: "run" } });

    const operations = section(/^Published operations/);
    fireEvent.click(operations.getByText("Add operation"));
    fireEvent.change(operations.getByLabelText("Operation name"), { target: { value: "refunds" } });
    fireEvent.change(operations.getByLabelText("Project"), { target: { value: "api" } });
    fireEvent.change(operations.getByLabelText("Owner workflow"), {
      target: { value: "approve-refund" },
    });
    fireEvent.change(operations.getByLabelText("Declared inputs (optional)"), {
      target: { value: "order-id, reason" },
    });
    fireEvent.change(operations.getByLabelText("Declared outputs (optional)"), {
      target: { value: "refund-id" },
    });
    fireEvent.click(operations.getByLabelText("shop"));

    const automations = section(/^Automations/);
    fireEvent.click(automations.getByText("Add automation"));
    fireEvent.change(automations.getByLabelText("Automation ID"), {
      target: { value: "bugs" },
    });
    fireEvent.change(automations.getByLabelText("Text"), { target: { value: "*" } });
    fireEvent.change(automations.getByLabelText("Project (optional)"), {
      target: { value: "api" },
    });
    fireEvent.change(automations.getByLabelText("Workflow (optional)"), {
      target: { value: "triage" },
    });
    fireEvent.click(automations.getByRole("button", { name: "Add label" }));
    fireEvent.change(automations.getByLabelText("Label"), { target: { value: "bug" } });

    fireEvent.click(screen.getByRole("button", { name: "Create workspace" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("workspace.save", {
        workspace: {
          id: "billing",
          name: "Billing",
          revision: 0,
          organization: "acme",
          administrators: ["carol"],
          projects: ["api"],
          knowledge: [],
          members: [{ subject: "team:payments", project: "api", access: "run" }],
          operations: [
            {
              name: "refunds",
              project: "api",
              workflow: "approve-refund",
              consumers: ["shop"],
              inputs: ["order-id", "reason"],
              outputs: ["refund-id"],
            },
          ],
          automations: [
            {
              id: "bugs",
              pattern: "*",
              project: "api",
              workflow: "triage",
              enabled: true,
              conditions: { labels: ["bug"] },
            },
          ],
        },
      }),
    );
  });

  it("lets a delegated administrator edit the members and the defaults, and nothing else", async () => {
    const initialWs: Workspace = {
      id: "payments",
      name: "Payments",
      revision: 4,
      organization: "acme",
      administrators: ["carol"],
      projects: ["api"],
      members: [{ subject: "bob", project: "api", access: "read" }],
      knowledge: ["runbook"],
      operations: [],
      automations: [
        {
          id: "refunds",
          source: "chat",
          pattern: "refund*",
          project: "api",
          enabled: true,
          conditions: { facts: { room: "C1" } },
        },
      ],
    };
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "team.list") return { can_manage: false, items: [] } as never;
      if (method === "workspace.save") {
        return { ...(params as WorkspaceSaveParams).workspace, revision: 5 } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <WorkspaceEditor
          initial={initialWs}
          catalog={[initialWs]}
          canConfigure={false}
          canRemove={false}
          onCancel={vi.fn()}
          onSaved={vi.fn()}
        />
      </QueryClientProvider>,
    );

    expect(screen.queryByRole("button", { name: "Remove workspace" })).toBeNull();
    expect((screen.getByLabelText("Name") as HTMLInputElement).disabled).toBe(true);
    expect(screen.queryByText(/^Automations/)).toBeNull();

    fireEvent.change(screen.getByLabelText("Access"), { target: { value: "run" } });
    const defaults = section(/^Defaults/);
    fireEvent.click(defaults.getByText("Add default"));
    expect(defaults.queryByLabelText("Workflow (optional)")).toBeNull();
    const [, id] = defaults.getAllByLabelText("Automation ID");
    const [, text] = defaults.getAllByLabelText("Text");
    if (!id || !text) throw new Error("no new default");
    fireEvent.change(id, { target: { value: "the-rest" } });
    fireEvent.change(text, { target: { value: "*" } });
    fireEvent.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("workspace.save", {
        workspace: {
          ...initialWs,
          members: [{ subject: "bob", project: "api", access: "run" }],
          automations: [
            ...(initialWs.automations ?? []),
            { id: "the-rest", pattern: "*", project: "api", enabled: true },
          ],
        },
      }),
    );
  });
});
