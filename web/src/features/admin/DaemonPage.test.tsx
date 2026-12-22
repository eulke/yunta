// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  MigrationPlanView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { DaemonPage } from "./DaemonPage";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const MAINT_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 90,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
  maintenance_reason: "missing column runs.open_findings",
};

const READY_STATUS: DaemonStatusView = {
  ...MAINT_STATUS,
  maintenance_reason: null,
};

const BLOCKING_PLAN: MigrationPlanView = {
  ready: false,
  maintenance_mode: true,
  schema_version: 7,
  supported_schema_version: 7,
  projection_version: 1,
  supported_projection_version: 1,
  items: [
    {
      id: "store.schema.repair",
      domain: "store_schema",
      severity: "blocking",
      risk: "schema_repair",
      target: "/tmp/home/.yunta/data/yunta.db",
      summary: "Repair missing column runs.open_findings",
      preview: "ALTER TABLE runs ADD COLUMN open_findings INTEGER NOT NULL DEFAULT 0;",
      backup_path: "/tmp/home/.yunta/data/yunta.db.bak-20261214",
      reversible: false,
      expected_revision: "schema-rev-7",
    },
  ],
};

const CLEAN_PLAN: MigrationPlanView = {
  ready: true,
  maintenance_mode: false,
  schema_version: 7,
  supported_schema_version: 7,
  projection_version: 1,
  supported_projection_version: 1,
  items: [],
};

describe("DaemonPage migrations", () => {
  it("renders blocking migrations, shows backup_path in 2-step confirmation, and applies with expected_revisions", async () => {
    let cleared = false;
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return (cleared ? READY_STATUS : MAINT_STATUS) as never;
      if (method === "migration.plan") return (cleared ? CLEAN_PLAN : BLOCKING_PLAN) as never;
      if (method === "migration.apply") {
        cleared = true;
        return {
          ok: true,
          maintenance_cleared: true,
          applied: [
            {
              id: "store.schema.repair",
              domain: "store_schema",
              detail: "repaired runs.open_findings",
              backup_path: "/tmp/home/.yunta/data/yunta.db.bak-20261214",
            },
          ],
          remaining: [],
        } as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <DaemonPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("store.schema.repair")).toBeTruthy();
    });
    expect(screen.getByText("blocking")).toBeTruthy();
    expect(screen.getByText("schema repair")).toBeTruthy();
    expect(screen.getByText("/tmp/home/.yunta/data/yunta.db.bak-20261214")).toBeTruthy();
    expect(screen.getByText(/ALTER TABLE runs ADD COLUMN open_findings/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Apply blocking migrations" }));

    const confirmBtn = screen.getByRole("button", {
      name: "Confirm apply blocking migrations",
    }) as HTMLButtonElement;
    expect(confirmBtn.disabled).toBe(true);
    expect(screen.getByText("Backup path before write:")).toBeTruthy();

    // Wait for the >= 400 ms arm lock on ConfirmModal.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 450));
    });
    expect(confirmBtn.disabled).toBe(false);

    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("migration.apply", {
        ids: ["store.schema.repair"],
        include_advisory: false,
        expected_revisions: { "store.schema.repair": "schema-rev-7" },
      });
    });
    await waitFor(() => {
      expect(screen.getByText("Migrations applied and Maintenance Mode cleared.")).toBeTruthy();
    });
  });

  it("shows read-only status and exact CLI command for non-Admin sessions", async () => {
    const runnerInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "runner",
      actor_id: "bob",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(runnerInit);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return MAINT_STATUS as never;
      if (method === "migration.plan") return BLOCKING_PLAN as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <DaemonPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("store.schema.repair")).toBeTruthy();
    });
    expect(screen.getByText("yunta migrate --apply")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Apply blocking migrations" })).toBeNull();
  });

  it("shows --include-advisory CLI hint for non-Admin when only advisory migrations remain", async () => {
    const runnerInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "runner",
      actor_id: "bob",
    };
    const advisoryOnlyPlan: MigrationPlanView = {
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
          summary: "Switch starter pinned models to auto",
          preview: "-    model: claude-sonnet-4-6\n",
          reversible: true,
          expected_revision: "sha-cfg-1",
        },
      ],
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(runnerInit);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "migration.plan") return advisoryOnlyPlan as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <DaemonPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("config.project.auto_models")).toBeTruthy();
    });
    expect(screen.getByText("yunta migrate --apply --include-advisory")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Apply advisory migrations" })).toBeNull();
  });

  it("says each warning and the state of the daemon's trust store", async () => {
    const missingStatus: DaemonStatusView = {
      ...READY_STATUS,
      warnings: ["the event log is 2 GiB"],
      trust: {
        missing: {
          code: "ca_bundle_unreadable",
          message: "`network.ca_bundle` names a file that cannot be read",
          fix: "point `network.ca_bundle` at a readable PEM file",
        },
      },
      notices: [
        { tone: "warning", text: "Warning: the event log is 2 GiB" },
        {
          tone: "problem",
          text: "The daemon has no trust store for its own HTTP clients: `network.ca_bundle` names a file that cannot be read",
          fix: "point `network.ca_bundle` at a readable PEM file",
        },
      ],
    };
    const adminInit: InitializeResult = {
      protocol_version: PROTOCOL_VERSION,
      server_version: "0.1.0",
      capabilities: ["web"],
      role: "admin",
      actor_id: "alice",
    };
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(adminInit);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return missingStatus as never;
      if (method === "migration.plan") return CLEAN_PLAN as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <DaemonPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("Warning: the event log is 2 GiB")).toBeTruthy();
    });
    expect(screen.getByRole("alert").textContent).toBe(
      "The daemon has no trust store for its own HTTP clients: `network.ca_bundle` names a file that cannot be readfix: point `network.ca_bundle` at a readable PEM file",
    );
    expect(screen.queryByText(/no system roots file/)).toBeNull();
  });
});
