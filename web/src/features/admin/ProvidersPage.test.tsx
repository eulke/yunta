// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  ProviderModelCatalogView,
  ProviderStatusView,
} from "../../protocol/generated";
import { ProvidersPage } from "./ProvidersPage";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const INIT_OK: InitializeResult = {
  protocol_version: 1,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "viewer",
  actor_id: "carol",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 15,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const PROVIDERS: ProviderStatusView[] = [
  { id: "codex", available: true, binary: "/usr/bin/codex", loopback_ipc: true, hosts: [] },
  { id: "acp", available: true, binary: "/usr/bin/acp", loopback_ipc: false, hosts: [] },
  { id: "claude", available: true, binary: "/usr/bin/claude", loopback_ipc: false, hosts: [] },
  { id: "offline", available: false, binary: "offline-cli", loopback_ipc: false, hosts: [] },
];

const CATALOGS: ProviderModelCatalogView[] = [
  {
    provider: "codex",
    supports_auto: true,
    source: "live",
    default_model: "gpt-codex-default",
    models: ["gpt-codex-default", "gpt-codex-mini"],
    note: "Queried inside read-only sandbox.",
  },
  {
    provider: "acp",
    supports_auto: true,
    source: "observed",
    models: ["gemini-observed"],
    note: "Observed from prior confined sessions.",
  },
  {
    provider: "claude",
    supports_auto: true,
    source: "rolling_aliases",
    default_model: "sonnet",
    models: ["sonnet", "opus", "haiku"],
  },
  {
    provider: "offline",
    supports_auto: false,
    source: "unavailable",
    models: [],
    note: "Binary not found on PATH.",
  },
  {
    provider: "custom-acp",
    supports_auto: true,
    source: "observed",
    models: ["custom-model-x"],
    note: "Catalog without matching provider.status entry.",
  },
];

describe("ProvidersPage", () => {
  it("renders supports_auto badge, discovery source pills, default_model, chips, standalone catalogs, and notes truthfully", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "provider.status") return PROVIDERS as never;
      if (method === "provider.models") return CATALOGS as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <ProvidersPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("codex")).toBeTruthy();
    });

    // Auto pill rendered for the 4 providers with supports_auto === true, not for offline.
    expect(screen.getAllByText("Auto (provider default)")).toHaveLength(4);

    // All 4 discovery source pills rendered truthfully.
    expect(screen.getByText("Live")).toBeTruthy();
    expect(screen.getAllByText("Observed")).toHaveLength(2);
    expect(screen.getByText("Rolling aliases")).toBeTruthy();
    expect(screen.getByText("Unavailable")).toBeTruthy();

    // Default model, chips, standalone catalog, and notes rendered.
    expect(screen.getAllByText("gpt-codex-default").length).toBeGreaterThanOrEqual(2);
    expect(screen.getByText("gpt-codex-mini")).toBeTruthy();
    expect(screen.getByText("gemini-observed")).toBeTruthy();
    expect(screen.getByText("custom-acp")).toBeTruthy();
    expect(screen.getByText("custom-model-x")).toBeTruthy();
    expect(screen.getByText("Queried inside read-only sandbox.")).toBeTruthy();
    expect(screen.getByText("Observed from prior confined sessions.")).toBeTruthy();
    expect(screen.getByText("Binary not found on PATH.")).toBeTruthy();
  });

  it("keeps loading skeleton while one of providersQuery or modelsQuery is still pending to avoid flicker", async () => {
    let resolveProviders!: (val: ProviderStatusView[]) => void;
    const providersPromise = new Promise<ProviderStatusView[]>((resolve) => {
      resolveProviders = resolve;
    });
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "provider.status") return (await providersPromise) as never;
      if (method === "provider.models") return CATALOGS as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <ProvidersPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByLabelText("Loading providers")).toBeTruthy();
    });
    // Must not transiently render standalone regroup or empty state while provider.status is pending.
    expect(screen.queryByText("No providers registered")).toBeNull();
    expect(screen.queryByText("codex")).toBeNull();

    resolveProviders(PROVIDERS);
    await waitFor(() => {
      expect(screen.getByText("codex")).toBeTruthy();
    });
  });

  it("renders provider gateway origin, access class, status pills, and diagnostic details", async () => {
    const gwProviders: ProviderStatusView[] = [
      {
        id: "claude-corp",
        available: true,
        binary: "claude",
        loopback_ipc: false,
        hosts: [],
        gateway: {
          id: "corp",
          origin: "http://127.0.0.1:18787",
          access: "private",
          direct_egress: false,
          state: "configured",
        },
      },
      {
        id: "codex-blocked",
        available: true,
        binary: "codex",
        loopback_ipc: false,
        hosts: [],
        gateway: {
          id: "personal-priv",
          access: "private",
          direct_egress: false,
          state: "policy_denied",
          detail: "personal private gateways are disabled by organization policy",
        },
      },
    ];
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "provider.status") return gwProviders as never;
      if (method === "provider.models") return [] as never;
      return {} as never;
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    render(
      <QueryClientProvider client={queryClient}>
        <ProvidersPage />
      </QueryClientProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText("claude-corp")).toBeTruthy();
    });
    expect(screen.getByText("corp")).toBeTruthy();
    expect(screen.getByText("http://127.0.0.1:18787")).toBeTruthy();
    expect(screen.getByText("Configured")).toBeTruthy();
    expect(screen.getByText("Policy denied")).toBeTruthy();
    expect(screen.getByText("unavailable")).toBeTruthy();
    expect(screen.queryByText("dynamic (resolved at launch)")).toBeNull();
    expect(
      screen.getByText("personal private gateways are disabled by organization policy"),
    ).toBeTruthy();
  });
});
