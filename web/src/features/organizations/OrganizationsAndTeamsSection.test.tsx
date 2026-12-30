// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { yuntaClient } from "../../protocol/client";
import { OrganizationsAndTeamsSection } from "./OrganizationsAndTeamsSection";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("OrganizationsAndTeamsSection", () => {
  it("creates, edits, and removes organizations and teams using server revisions", async () => {
    let orgs: Array<{
      id: string;
      name: string;
      revision: number;
      owners: string[];
      projects: string[];
    }> = [];
    let teams: Array<{
      id: string;
      name: string;
      revision: number;
      organization: string;
      members: string[];
      projects: string[];
    }> = [];

    let enabled = false;
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "project.list") {
        return { items: ["api=/repos/api", "web=/repos/web"] } as never;
      }
      if (method === "workspace.enabled") {
        return enabled as never;
      }
      if (method === "workspace.list") {
        return { can_manage: true, items: [] } as never;
      }
      if (method === "organization.list") {
        return {
          can_manage: true,
          can_create: true,
          managed_ids: orgs.map((o) => o.id),
          items: orgs,
        } as never;
      }
      if (method === "team.list") {
        return { can_manage: true, items: teams } as never;
      }
      if (method === "organization.save") {
        const org = (params as { organization: (typeof orgs)[number] }).organization;
        const saved = { ...org, revision: org.revision + 1 };
        orgs = [...orgs.filter((item) => item.id !== saved.id), saved];
        enabled = true;
        return saved as never;
      }
      if (method === "organization.remove") {
        const { id } = params as { id: string; revision: number };
        orgs = orgs.filter((item) => item.id !== id);
        return { ok: true } as never;
      }
      if (method === "team.save") {
        const team = (params as { team: (typeof teams)[number] }).team;
        const saved = { ...team, revision: team.revision + 1 };
        teams = [...teams.filter((item) => item.id !== saved.id), saved];
        return saved as never;
      }
      if (method === "team.remove") {
        const { id } = params as { id: string; revision: number };
        teams = teams.filter((item) => item.id !== id);
        return { ok: true } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={qc}>
        <OrganizationsAndTeamsSection workspaceReady />
      </QueryClientProvider>,
    );

    // Create organization — warns before saving the first organization (`workspace.enabled === false`)
    fireEvent.click(await screen.findByRole("button", { name: "New organization" }));
    const orgDialog = within(screen.getByRole("dialog", { name: "New organization" }));
    expect(
      await orgDialog.findByText(/activates workspace project grants server-wide/i),
    ).toBeTruthy();
    fireEvent.change(orgDialog.getByLabelText("Organization name"), {
      target: { value: "Acme Platform" },
    });
    fireEvent.change(orgDialog.getByLabelText("Owners"), { target: { value: "alice" } });
    fireEvent.click(orgDialog.getByRole("button", { name: "Add owner" }));
    fireEvent.click(orgDialog.getByLabelText("api"));
    fireEvent.click(orgDialog.getByLabelText("web"));
    fireEvent.click(orgDialog.getByRole("button", { name: "Create organization" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("organization.save", {
        organization: {
          id: "acme-platform",
          name: "Acme Platform",
          revision: 0,
          owners: ["alice"],
          projects: ["api", "web"],
        },
      }),
    );
    expect(await screen.findByText("Acme Platform")).toBeTruthy();

    // Create team owning `api`
    fireEvent.click(screen.getByRole("button", { name: "New team" }));
    const teamDialog = within(screen.getByRole("dialog", { name: "New team" }));
    fireEvent.change(teamDialog.getByLabelText("Team name"), {
      target: { value: "Payments Core" },
    });
    fireEvent.change(teamDialog.getByLabelText("Team members"), { target: { value: "bob" } });
    fireEvent.click(teamDialog.getByRole("button", { name: "Add member" }));
    fireEvent.click(teamDialog.getByLabelText("api"));
    fireEvent.click(teamDialog.getByRole("button", { name: "Create team" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("team.save", {
        team: {
          id: "payments-core",
          name: "Payments Core",
          revision: 0,
          organization: "acme-platform",
          members: ["bob"],
          projects: ["api"],
        },
      }),
    );
    expect(await screen.findByText("team:payments-core")).toBeTruthy();

    // Remove team with CAS revision
    fireEvent.click(screen.getByRole("button", { name: "Edit team Payments Core" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove team" }));
    const confirmTeam = within(screen.getByRole("dialog", { name: "Remove team?" }));
    const confirmTeamBtn = confirmTeam.getByRole<HTMLButtonElement>("button", {
      name: "Remove team",
    });
    await waitFor(() => expect(confirmTeamBtn.disabled).toBe(false));
    fireEvent.click(confirmTeamBtn);

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("team.remove", { id: "payments-core", revision: 1 }),
    );

    // Remove organization with CAS revision
    fireEvent.click(screen.getByRole("button", { name: "Edit organization Acme Platform" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove organization" }));
    const confirmOrg = within(screen.getByRole("dialog", { name: "Remove organization?" }));
    const confirmOrgBtn = confirmOrg.getByRole<HTMLButtonElement>("button", {
      name: "Remove organization",
    });
    await waitFor(() => expect(confirmOrgBtn.disabled).toBe(false));
    fireEvent.click(confirmOrgBtn);

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("organization.remove", {
        id: "acme-platform",
        revision: 1,
      }),
    );
  });

  it("hides management controls when server sets can_manage to false", async () => {
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "project.list") return { items: ["api=/repos/api"] } as never;
      if (method === "workspace.list") return { can_manage: false, items: [] } as never;
      if (method === "organization.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "acme",
              name: "Acme",
              revision: 2,
              owners: ["alice"],
              projects: ["api"],
            },
          ],
        } as never;
      }
      if (method === "team.list") {
        return {
          can_manage: false,
          items: [
            {
              id: "core",
              name: "Core",
              revision: 3,
              organization: "acme",
              members: ["bob"],
              projects: ["api"],
            },
          ],
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <OrganizationsAndTeamsSection workspaceReady />
      </QueryClientProvider>,
    );

    expect(await screen.findByRole("heading", { name: "Acme" })).toBeTruthy();
    expect(await screen.findByText("team:core")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "New organization" })).toBeNull();
    expect(screen.queryByRole("button", { name: "New team" })).toBeNull();
    expect(screen.queryByRole("button", { name: /Edit organization/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /Edit team/ })).toBeNull();
  });

  it("restricts organization owners to editing name/owners and teams in owned organizations only", async () => {
    const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "project.list")
        return { items: ["api=/repos/api", "vault=/repos/vault"] } as never;
      if (method === "workspace.list") return { can_manage: true, items: [] } as never;
      if (method === "organization.list") {
        return {
          can_manage: true,
          can_create: false,
          managed_ids: ["acme"],
          items: [
            { id: "acme", name: "Acme", revision: 2, owners: ["olivia"], projects: ["api"] },
            { id: "beta", name: "Beta", revision: 3, owners: [], projects: ["vault"] },
          ],
        } as never;
      }
      if (method === "team.list") {
        return {
          can_manage: true,
          items: [
            {
              id: "acme-core",
              name: "Acme Core",
              revision: 4,
              organization: "acme",
              members: ["bob"],
              projects: ["api"],
            },
            {
              id: "beta-sec",
              name: "Beta Sec",
              revision: 5,
              organization: "beta",
              members: ["olivia"],
              projects: ["vault"],
            },
          ],
        } as never;
      }
      if (method === "organization.save") {
        return {
          ...(params as { organization: Record<string, unknown> }).organization,
          revision: 3,
        } as never;
      }
      throw new Error(`Unexpected method ${method}`);
    });

    render(
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <OrganizationsAndTeamsSection workspaceReady />
      </QueryClientProvider>,
    );

    expect(await screen.findByRole("heading", { name: "Acme" })).toBeTruthy();
    expect(screen.getByRole("heading", { name: "Beta" })).toBeTruthy();

    // Org owner cannot create organizations or edit unowned org/teams.
    expect(screen.queryByRole("button", { name: "New organization" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit organization Beta" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit team Beta Sec" })).toBeNull();

    // Can edit owned org name/owners only (projects disabled, no delete button).
    fireEvent.click(screen.getByRole("button", { name: "Edit organization Acme" }));
    const dialog = within(screen.getByRole("dialog", { name: "Edit organization" }));
    expect(dialog.queryByRole("button", { name: "Remove organization" })).toBeNull();
    expect((dialog.getByLabelText("api") as HTMLInputElement).disabled).toBe(true);
    fireEvent.change(dialog.getByLabelText("Organization name"), {
      target: { value: "Acme Renamed" },
    });
    fireEvent.click(dialog.getByRole("button", { name: "Save organization" }));

    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("organization.save", {
        organization: {
          id: "acme",
          name: "Acme Renamed",
          revision: 2,
          owners: ["olivia"],
          projects: ["api"],
        },
      }),
    );

    // New team dropdown only offers owned org `acme`, never `beta`.
    fireEvent.click(screen.getByRole("button", { name: "New team" }));
    const teamDialog = within(screen.getByRole("dialog", { name: "New team" }));
    const orgSelect = teamDialog.getByLabelText<HTMLSelectElement>("Organization");
    expect(Array.from(orgSelect.options, (o) => o.value)).toEqual(["", "acme"]);
  });
});
