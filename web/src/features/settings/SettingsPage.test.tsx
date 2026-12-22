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

describe("SettingsPage", () => {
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
