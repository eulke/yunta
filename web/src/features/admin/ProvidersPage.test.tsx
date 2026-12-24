// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  ProviderModelCatalogView,
  ProviderProbeResult,
  ProviderStatusView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { ProvidersPage } from "./ProvidersPage";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const INIT_OK: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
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

    expect(screen.queryByRole("button", { name: "Probe" })).toBeNull();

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

  it("renders provider gateway origin, access class, status pills, and launch issues", async () => {
    const gwProviders: ProviderStatusView[] = [
      {
        id: "claude-corp",
        available: true,
        binary: "claude",
        loopback_ipc: false,
        hosts: [],
        gateway: {
          builtin: false,
          origin: "http://127.0.0.1:18787",
          access: "private",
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
          builtin: true,
          access: "private",
          state: "policy_denied",
        },
        issues: [
          {
            code: "policy_personal_private_gateway_denied",
            message: "personal private gateways are disabled by organization policy",
            fix: "declare the provider at organization scope",
          },
        ],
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
    expect(screen.getByText("declared")).toBeTruthy();
    expect(screen.getByText("yunta-server")).toBeTruthy();
    expect(screen.getByText("http://127.0.0.1:18787")).toBeTruthy();
    expect(screen.getByText("Configured")).toBeTruthy();
    expect(screen.getByText("Policy denied")).toBeTruthy();
    expect(screen.getByText("unavailable")).toBeTruthy();
    expect(screen.queryByText("dynamic (resolved at launch)")).toBeNull();
    expect(
      screen.getByText(/personal private gateways are disabled by organization policy/),
    ).toBeTruthy();
    expect(screen.getByText("(policy_personal_private_gateway_denied)")).toBeTruthy();
    expect(screen.getByText("fix: declare the provider at organization scope")).toBeTruthy();
  });

  it("shows a provider's issues, runs the probe and paints its typed answer", async () => {
    const routeIssue = {
      code: "machine_base_url_undeclared",
      message: "http://127.0.0.1:18787 is not declared",
      fix: "providers.claude.gateway: { url: http://127.0.0.1:18787, access: private }",
    };
    const probeProviders: ProviderStatusView[] = [
      {
        id: "claude",
        available: true,
        binary: "claude",
        loopback_ipc: false,
        hosts: ["api.anthropic.com"],
        issues: [routeIssue],
      },
      { id: "codex", available: true, binary: "codex", loopback_ipc: false, hosts: [] },
    ];
    const answer: ProviderProbeResult = {
      provider: "claude",
      cli: { name: "claude", version: "2.1.352", path: "/usr/local/bin/claude" },
      machine: {
        files: ["/Library/Application Support/ClaudeCode/managed-settings.json"],
        settings: [
          { key: "env.ANTHROPIC_BASE_URL", value: "http://127.0.0.1:18787" },
          { key: "apiKeyHelper" },
        ],
        note: "Claude Code applies these above anything Yunta passes.",
      },
      plan: {
        loads: "run",
        lines: [
          {
            part: "home",
            text: "your ~/.claude, personal content off",
            detail: '--setting-sources ""',
          },
          { part: "route", text: routeIssue.message, problem: routeIssue },
        ],
      },
      proof: [
        { step: { kind: "starts" }, state: "passed", text: "starts inside the sandbox" },
        {
          step: { kind: "helper" },
          state: "failed",
          text: "the organization's helper fails inside the sandbox and works outside it",
          seen: ["inside   exit 2", "outside  exit 0"],
          fix: 'permissions.read.allow: ["~/corp"]',
        },
        { step: { kind: "turn" }, state: "not_run", text: "no turn sent: a step above failed" },
      ],
      problems: 2,
      verdict: "Not ready: 2 problems.",
    };
    const probeCalls: unknown[] = [];
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...INIT_OK, role: "admin" });
    vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "provider.status") return probeProviders as never;
      if (method === "provider.models") return [] as never;
      if (method === "provider.probe") {
        probeCalls.push(params);
        if ((params as { provider: string }).provider === "claude") return answer as never;
        throw new YuntaRpcError({ code: "forbidden", fix: "ask an admin to probe" });
      }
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
      expect(screen.getByRole("heading", { name: "claude" })).toBeTruthy();
    });
    expect(screen.getByText(/is not declared/)).toBeTruthy();
    expect(screen.getByText(`fix: ${routeIssue.fix}`)).toBeTruthy();
    expect(probeCalls).toEqual([]);

    const [claudeProbe, codexProbe] = screen.getAllByRole("button", { name: "Probe" });
    fireEvent.click(claudeProbe as HTMLElement);
    fireEvent.click(codexProbe as HTMLElement);

    await waitFor(() => {
      expect(screen.getByText("Not ready: 2 problems.")).toBeTruthy();
    });
    expect(probeCalls).toEqual([{ provider: "claude" }, { provider: "codex" }]);
    for (const text of [
      "claude  2.1.352  /usr/local/bin/claude",
      "This machine",
      "env.ANTHROPIC_BASE_URL http://127.0.0.1:18787",
      "apiKeyHelper set, not shown",
      "Plan (loads: run)",
      "\u2713 starts inside the sandbox",
      "\u2715 the organization's helper fails inside the sandbox and works outside it",
      "inside   exit 2",
      'fix: permissions.read.allow: ["~/corp"]',
      "\u00b7 no turn sent: a step above failed",
    ]) {
      expect(screen.getByText(text, { normalizer: (s) => s })).toBeTruthy();
    }
    expect(screen.getByText(`\u2715 ${routeIssue.message}`, { normalizer: (s) => s })).toBeTruthy();
    expect(await screen.findByText("Probe failed: ask an admin to probe")).toBeTruthy();

    const press = (name: string) =>
      fireEvent.click(screen.getAllByRole("button", { name })[0] as HTMLElement);
    press("Test with one turn");
    expect(
      screen.getByText("Send one test turn to claude? It uses tokens and may incur a charge."),
    ).toBeTruthy();
    press("Cancel");
    expect(screen.queryByRole("button", { name: "Send one test turn" })).toBeNull();
    expect(probeCalls).toHaveLength(2);
    press("Test with one turn");
    press("Send one test turn");
    await waitFor(() => expect(probeCalls).toHaveLength(3));
    expect(probeCalls[2]).toEqual({ provider: "claude", turn: true });
    expect(screen.queryByRole("button", { name: "Send one test turn" })).toBeNull();
  });
});
