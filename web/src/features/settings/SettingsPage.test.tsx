// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ThemeProvider } from "../../lib/theme";
import { PROTOCOL_VERSION } from "../../protocol/generated";

vi.mock("../../lib/domainWasm", () => ({
  loadDomainWasm: vi.fn().mockRejectedValue(new Error("wasm unavailable in jsdom test")),
}));

import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  ConfigEditParams,
  ConfigField,
  ConfigForm,
  ConfigSourceView,
  DaemonStatusView,
  InitializeResult,
  MigrationPlanView,
  ProjectInitView,
} from "../../protocol/generated";
import { SettingsPage, type SettingsScope } from "./SettingsPage";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function renderSettings(scope: SettingsScope, queryClient: QueryClient) {
  const rootRoute = createRootRoute({
    component: () => <SettingsPage scope={scope} />,
  });
  const settingsRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/settings/$scope",
    component: () => null,
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([settingsRoute]),
    history: createMemoryHistory({ initialEntries: [`/settings/${scope}`] }),
  });

  return render(
    <ThemeProvider>
      <QueryClientProvider client={queryClient}>
        <RouterProvider router={router} />
      </QueryClientProvider>
    </ThemeProvider>,
  );
}

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 25,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const SAMPLE_EFFECTIVE_CONFIG = {
  workspace: {
    branch_template: `yunta/${"$"}{workflow.name}/${"$"}{run.short_id}`,
    worktree_template: `${"$"}{project.slug}/${"$"}{run.short_id}`,
  },
  limits: { weighted_tokens_per_run: 0 },
};

const INIT_PREVIEW: ProjectInitView = {
  ok: true,
  dry_run: true,
  wrote_config: false,
  project_root: "/tmp/repo",
  primary_provider: "claude",
  detected_providers: ["claude"],
  test_command: "cargo test",
  read_allow: [],
  config_yaml: "runners:\n  builder:\n    provider: claude\n",
};

const BASE: ConfigField = {
  label: "Base branch",
  path: ["project", "base"],
  section: "General",
  kind: "text",
  description: "Default branch",
  options: [],
  effective: "main",
};
const BRANCH: ConfigField = {
  label: "Branch template",
  path: ["workspace", "branch", "template"],
  section: "Workspace",
  kind: "text",
  description: "Naming pattern",
  options: [],
  effective: "main",
};
const SOURCE = "# local\nversion: 1\n";
function mountFields(
  preview: (request: ConfigEditParams) => ConfigForm | Promise<ConfigForm>,
  role: "admin" | "runner" = "admin",
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let disk: ConfigSourceView = { scope: "project", source: SOURCE, revision: "rev-a" };
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role,
    actor_id: "alice",
  });
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "config.get")
      return ((params as { scope?: string }).scope ? disk : SAMPLE_EFFECTIVE_CONFIG) as never;
    if (method === "config.edit") return (await preview(params as ConfigEditParams)) as never;
    if (method === "config.save")
      disk = { scope: "project", source: (params as { source: string }).source, revision: "rev-b" };
    if (method === "migration.plan") return { items: [] } as never;
    if (method === "adoption.status") return null as never;
    return {} as never;
  });
  renderSettings("project", client);
  return { call, client };
}

describe("SettingsPage", () => {
  it("edits the workspace template, previews it and saves the exact source with its original revision", async () => {
    const updated = `${SOURCE}workspace:\n  branch: fix\n`;
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? updated : source,
      values: edits ? { workspace: { branch: { template: "fix" } } } : {},
      fields: [BASE, BRANCH],
    }));
    await screen.findByLabelText("Base branch");
    expect(screen.queryByLabelText("project configuration YAML")).toBeNull();
    fireEvent.change(screen.getByLabelText("Search settings"), { target: { value: "naming" } });
    fireEvent.change(screen.getByLabelText("Branch template"), { target: { value: "fix" } });
    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("config.edit", {
        scope: "project",
        source: SOURCE,
        edits: [{ op: "set", path: BRANCH.path, value: "fix" }],
      }),
    );
    expect(call).toHaveBeenCalledWith(
      "workspace.preview",
      expect.objectContaining({ config: expect.objectContaining({ branch: { template: "fix" } }) }),
    );
    expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    expect(
      (screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement).value,
    ).toEqual(updated);
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Configuration saved.");
    expect(call).toHaveBeenCalledWith("config.save", {
      scope: "project",
      source: updated,
      expected: { kind: "revision", sha256: "rev-a" },
    });
  });
  it("keeps unfinished values across categories and rejects stale responses, even during a disk conflict", async () => {
    let resolve!: (value: ConfigForm) => void;
    const deferred = new Promise<ConfigForm>((done) => {
      resolve = done;
    });
    const { call, client } = mountFields(({ source, edits }) => {
      const edit = edits?.[0];
      if (edit?.op === "set") {
        if (edit.value === "slow") return deferred;
        if (edit.value === "bad") throw new Error("Invalid base branch");
        return {
          source: `${SOURCE}project: {base: good}`,
          fields: [BASE],
          values: { project: { base: "good" } },
        };
      }
      return { source, fields: [BASE], values: {} };
    });
    const input = await screen.findByLabelText("Base branch");
    fireEvent.change(input, { target: { value: "slow" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: [{ op: "set", path: BASE.path, value: "slow" }] }),
      ),
    );
    fireEvent.change(input, { target: { value: "bad" } });
    fireEvent.click(screen.getByRole("button", { name: "Commands" }));
    expect(await screen.findByText(/Invalid base branch/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "General" }));
    expect((screen.getByLabelText("Base branch") as HTMLInputElement).value).toBe("bad");
    expect(
      (screen.getByRole("button", { name: "Advanced YAML" }) as HTMLButtonElement).disabled,
    ).toBe(true);
    client.setQueriesData(
      { queryKey: ["config", "project"] },
      { scope: "project", source: "external", revision: "rev-new" },
    );
    await screen.findByText(/changed on disk while you were editing/);
    fireEvent.change(screen.getByLabelText("Base branch"), { target: { value: "good" } });
    await waitFor(() =>
      expect(
        (screen.getByRole("button", { name: "Advanced YAML" }) as HTMLButtonElement).disabled,
      ).toBe(false),
    );
    resolve({ source: "older", fields: [BASE], values: { project: { base: "slow" } } });
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    expect(
      (screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement).value,
    ).toContain("good");
    expect((screen.getByRole("button", { name: "Save" }) as HTMLButtonElement).disabled).toBe(true);
  });
  it("applies an exact path edit for a dotted runner name and resets only that field", async () => {
    const { call } = mountFields(({ source, edits }) => {
      const op = edits?.[0];
      return {
        source: op ? SOURCE + op.op : source,
        fields: [BASE],
        values: {
          runners: {
            "code.review": {
              provider: "claude",
              ...(op?.op === "unset" ? {} : { model: op?.value ?? "sonnet" }),
            },
          },
        },
      };
    });
    fireEvent.click(await screen.findByRole("button", { name: "Runners" }));
    fireEvent.click(screen.getByRole("button", { name: /code.review/ }));
    fireEvent.change(screen.getByLabelText("Model"), { target: { value: "opus" } });
    const path = ["runners", "code.review", "model"];
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: [{ op: "set", path, value: "opus" }] }),
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "Reset Model" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: [{ op: "unset", path }] }),
      ),
    );
    expect((screen.getByLabelText("Model") as HTMLInputElement).value).toBe("");
  });
  it.each([
    ["Runners", "runner", "Provider", "codex", { provider: "codex" }],
    ["Providers", "provider", "Launch with", "claude", { cli: "claude" }],
    ["Commands", "command", "Command", "cargo test", { cmd: "cargo test" }],
  ] as const)(
    "creates %s in the draft and waits for an explicit save",
    async (section, entry, field, value, expected) => {
      const { call } = mountFields(({ source, edits }) => ({
        source: edits ? `${source}# staged` : source,
        fields: [BASE],
        values: edits ? { [section.toLowerCase()]: { checks: expected } } : {},
      }));
      fireEvent.click(await screen.findByRole("button", { name: section }));
      fireEvent.click(screen.getByRole("button", { name: `Add ${entry}` }));
      fireEvent.change(screen.getByLabelText("Name"), { target: { value: "checks" } });
      fireEvent.change(screen.getByLabelText(field), { target: { value } });
      fireEvent.click(screen.getByRole("button", { name: "Add to draft" }));
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith(
          "config.edit",
          expect.objectContaining({
            edits: [{ op: "set", path: [section.toLowerCase(), "checks"], value: expected }],
          }),
        ),
      );
      expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
      expect(call).not.toHaveBeenCalledWith("provider.models", expect.anything());
    },
  );
  it("repairs unsupported YAML without losing it or replacing the revision", async () => {
    const { call } = mountFields(({ source }) => {
      if (source === SOURCE) throw new Error("Unknown key in configuration");
      return { source, fields: [BASE], values: {} };
    });
    await screen.findByText(/Unknown key in configuration/);
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    const input = screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement;
    expect(input.value).toBe(SOURCE);
    fireEvent.change(input, { target: { value: "version: 1\n" } });
    fireEvent.click(screen.getByRole("button", { name: "Fields" }));
    await screen.findByLabelText("Base branch");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("config.save", {
        scope: "project",
        source: "version: 1\n",
        expected: { kind: "revision", sha256: "rev-a" },
      }),
    );
  });
  it("keeps fields and Advanced read-only when the session cannot save", async () => {
    mountFields(({ source }) => ({ source, fields: [BASE], values: {} }), "runner");
    expect((await screen.findByLabelText("Base branch")).matches(":disabled")).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    expect(
      (screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement).readOnly,
    ).toBe(true);
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
  });
  it("shows inline starter initialization for Admin when project config revision is null and initializes cleanly", async () => {
    let projectConfig: ConfigSourceView = {
      scope: "project",
      source: "",
      revision: null,
    };
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return { active: false, gateway_enabled: false, policy: {} } as never;
      }
      if (method === "adoption.status") return null as never;
      if (method === "migration.plan") {
        return {
          ready: true,
          maintenance_mode: false,
          schema_version: 7,
          supported_schema_version: 7,
          projection_version: 1,
          supported_projection_version: 1,
          items: [],
        } satisfies MigrationPlanView as never;
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") return projectConfig as never;
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      if (method === "project.init") {
        const p = params as { dry_run?: boolean };
        if (p.dry_run) return INIT_PREVIEW as never;
        projectConfig = {
          scope: "project",
          source: INIT_PREVIEW.config_yaml,
          revision: "rev-init-1234",
        };
        return { ...INIT_PREVIEW, dry_run: false, wrote_config: true } as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderSettings("project", queryClient);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Initialize starter config" })).toBeTruthy();
      expect(screen.getByText("cargo test")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Initialize starter config" }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("project.init", { dry_run: false });
    });
    await waitFor(() => {
      expect(screen.getByText("Initialized .yunta/config.yaml.")).toBeTruthy();
    });
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    await waitFor(() => {
      expect(
        (screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement).value,
      ).toContain("provider: claude");
    });
    expect(screen.queryByText(/changed on disk while you were editing/i)).toBeNull();
  });

  it("hides Save and Initialize controls for non-Admin Runner sessions", async () => {
    const runnerInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "runner",
      actor_id: "bob",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(runnerInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return { active: false, gateway_enabled: false, policy: {} } as never;
      }
      if (method === "adoption.status") return null as never;
      if (method === "migration.plan") {
        return {
          ready: true,
          maintenance_mode: false,
          schema_version: 7,
          supported_schema_version: 7,
          projection_version: 1,
          supported_projection_version: 1,
          items: [
            {
              id: "config.project.auto_models",
              domain: "config_yaml",
              severity: "advisory",
              risk: "user_file_edit",
              target: ".yunta/config.yaml",
              summary: "Remove prior starter pinned model from 1 runner",
              preview: "-    model: claude-sonnet-4-6\n",
              reversible: true,
              expected_revision: "sha-before-mig",
            },
          ],
        } satisfies MigrationPlanView as never;
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") {
          return { scope: "project", source: "", revision: null } as never;
        }
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderSettings("project", queryClient);

    await waitFor(() => {
      expect(screen.getByText(/ask a project admin to initialize or edit/i)).toBeTruthy();
      expect(screen.getByText("yunta migrate --apply --include-advisory")).toBeTruthy();
    });
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Initialize starter config" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Apply migration" })).toBeNull();
    expect(callSpy).not.toHaveBeenCalledWith("project.init", expect.anything());
  });

  it("shows advisory ConfigYaml migration diff and applies with CAS expected_revisions without false conflict on save", async () => {
    let projectConfig: ConfigSourceView = {
      scope: "project",
      source: "runners:\n  builder:\n    provider: claude\n    model: claude-sonnet-4-6\n",
      revision: "sha-before-mig",
    };
    let migrated = false;
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return { active: false, gateway_enabled: false, policy: {} } as never;
      }
      if (method === "adoption.status") return null as never;
      if (method === "migration.plan") {
        return {
          ready: true,
          maintenance_mode: false,
          schema_version: 7,
          supported_schema_version: 7,
          projection_version: 1,
          supported_projection_version: 1,
          items: migrated
            ? []
            : [
                {
                  id: "config.project.auto_models",
                  domain: "config_yaml",
                  severity: "advisory",
                  risk: "user_file_edit",
                  target: ".yunta/config.yaml",
                  summary: "Remove prior starter pinned model from 1 runner",
                  preview: "-    model: claude-sonnet-4-6\n",
                  reversible: true,
                  expected_revision: "sha-before-mig",
                },
              ],
        } satisfies MigrationPlanView as never;
      }
      if (method === "migration.apply") {
        migrated = true;
        projectConfig = {
          scope: "project",
          source: "runners:\n  builder:\n    provider: claude\n",
          revision: "sha-after-mig",
        };
        return {
          ok: true,
          maintenance_cleared: false,
          applied: [
            {
              id: "config.project.auto_models",
              domain: "config_yaml",
              detail: "removed pinned model from 1 runner",
            },
          ],
          remaining: [],
        } as never;
      }
      if (method === "config.save") {
        const p = params as { source: string };
        projectConfig = {
          scope: "project",
          source: p.source,
          revision: "sha-saved-edit",
        };
        return { ok: true } as never;
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") return projectConfig as never;
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderSettings("project", queryClient);

    await waitFor(() => {
      expect(screen.getByText("config.project.auto_models")).toBeTruthy();
    });
    expect(callSpy).not.toHaveBeenCalledWith("migration.apply", expect.anything());

    fireEvent.click(screen.getByRole("button", { name: "Apply migration" }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("migration.apply", {
        ids: ["config.project.auto_models"],
        include_advisory: true,
        expected_revisions: { "config.project.auto_models": "sha-before-mig" },
      });
    });
    await waitFor(() => {
      expect(screen.getByText("Configuration migration applied.")).toBeTruthy();
    });

    // Save a manual edit and ensure only one invalidation refetch runs and no false conflict appears.
    const projectGetsBeforeSave = callSpy.mock.calls.filter(
      ([m, p]) => m === "config.get" && (p as { scope?: string })?.scope === "project",
    ).length;

    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    const textarea = screen.getByLabelText("project configuration YAML");
    fireEvent.change(textarea, {
      target: { value: "runners:\n  builder:\n    provider: claude\n# comment\n" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => {
      expect(screen.getByText("Configuration saved.")).toBeTruthy();
    });
    expect(screen.queryByText(/changed on disk while you were editing/i)).toBeNull();
    const projectGetsAfterSave = callSpy.mock.calls.filter(
      ([m, p]) => m === "config.get" && (p as { scope?: string })?.scope === "project",
    ).length;
    expect(projectGetsAfterSave - projectGetsBeforeSave).toBe(1);
  });

  it("refreshes migration.plan and config.get when migration.apply returns a CAS stale_revision conflict", async () => {
    let planVersion = 1;
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return { active: false, gateway_enabled: false, policy: {} } as never;
      }
      if (method === "adoption.status") return null as never;
      if (method === "migration.plan") {
        return {
          ready: true,
          maintenance_mode: false,
          schema_version: 7,
          supported_schema_version: 7,
          projection_version: 1,
          supported_projection_version: 1,
          items: [
            {
              id: "config.project.auto_models",
              domain: "config_yaml",
              severity: "advisory",
              risk: "user_file_edit",
              target: ".yunta/config.yaml",
              summary: "Remove prior starter pinned model from 1 runner",
              preview: "-    model: claude-sonnet-4-6\n",
              reversible: true,
              expected_revision: planVersion === 1 ? "sha-stale" : "sha-fresh",
            },
          ],
        } satisfies MigrationPlanView as never;
      }
      if (method === "migration.apply") {
        planVersion = 2;
        throw new YuntaRpcError({
          code: "conflict",
          rule: "stale_revision",
          fix: "Configuration changed on disk; reload migration plan and retry.",
          data: { found: "sha-fresh" },
        });
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") {
          return {
            scope: "project",
            source: "runners:\n  builder:\n    provider: claude\n",
            revision: planVersion === 1 ? "sha-stale" : "sha-fresh",
          } as never;
        }
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    renderSettings("project", queryClient);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Apply migration" })).toBeTruthy();
    });
    const planCallsBefore = callSpy.mock.calls.filter(([m]) => m === "migration.plan").length;

    fireEvent.click(screen.getByRole("button", { name: "Apply migration" }));

    await waitFor(() => {
      expect(
        screen.getByText("Configuration changed on disk; reload migration plan and retry."),
      ).toBeTruthy();
    });
    await waitFor(() => {
      const planCallsAfter = callSpy.mock.calls.filter(([m]) => m === "migration.plan").length;
      expect(planCallsAfter).toBeGreaterThan(planCallsBefore);
    });
  });

  it("falls back to daemon workspace.preview when WASM fails, surfaces config.check errors, and requires 2-step confirmation for Promote level", async () => {
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "policy.status") {
        return {
          active: false,
          gateway_enabled: false,
          policy: { adoption_max_level: 3 },
        } as never;
      }
      if (method === "adoption.status") {
        return {
          pack_ref: "starter/fragua",
          project_id: "default",
          current_level: "repro_only",
          effective_level: "repro_only",
          policy_max_level: "selective_auto_merge",
        } as never;
      }
      if (method === "migration.plan") {
        return {
          ready: true,
          maintenance_mode: false,
          schema_version: 8,
          supported_schema_version: 8,
          projection_version: 1,
          supported_projection_version: 1,
          items: [],
        } satisfies MigrationPlanView as never;
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") {
          return {
            scope: "project",
            source: "runners:\n  builder:\n    provider: claude\n",
            revision: "rev-1",
          } as never;
        }
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      if (method === "config.edit")
        return {
          source: (params as ConfigEditParams).source,
          fields: [BRANCH],
          values: {},
        } as never;
      if (method === "workspace.preview") {
        return {
          branch_name: "yunta/fragua/01arz3nd",
          worktree_rel_path: "acme-payments-api/01arz3nd",
        } as never;
      }
      if (method === "config.check") {
        throw new YuntaRpcError({ code: "invalid", fix: "Unknown key `bogus` in config.yaml." });
      }
      if (method === "adoption.promote") {
        return { ok: true } as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderSettings("project", queryClient);

    // Fallback to workspace.preview resolves branch & worktree when loadDomainWasm rejects.
    await waitFor(() => {
      expect(screen.getByText("yunta/fragua/01arz3nd")).toBeTruthy();
      expect(screen.getByText("acme-payments-api/01arz3nd")).toBeTruthy();
    });

    // config.check RPC error is surfaced cleanly.
    fireEvent.click(screen.getByRole("button", { name: /^validate$/i }));
    await waitFor(() => {
      expect(screen.getByText("Unknown key `bogus` in config.yaml.")).toBeTruthy();
    });

    // Clicking Promote level opens 2-step confirmation modal instead of immediately calling RPC.
    fireEvent.click(screen.getByRole("button", { name: /promote level/i }));
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: /promote project adoption level/i })).toBeTruthy();
    });
    expect(callSpy).not.toHaveBeenCalledWith("adoption.promote", expect.anything());
  });
});
