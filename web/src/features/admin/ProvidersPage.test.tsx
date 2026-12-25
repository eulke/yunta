// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  Model,
  ModelRefresh,
  ProviderModelsParams,
  ProviderModelsView,
  ProviderProbeResult,
  ProviderStatusView,
} from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { PICKER_SCRIPT } from "../models/pickerScript";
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
  { id: "claude", available: true, binary: "/usr/bin/claude", loopback_ipc: false, hosts: [] },
  { id: "offline", available: false, binary: "offline-cli", loopback_ipc: false, hosts: [] },
];

const NOW = Date.now();
const [CLAUDE, CODEX, ANTIGRAVITY] = PICKER_SCRIPT.lists as [
  ProviderModelsView,
  ProviderModelsView,
  ProviderModelsView,
];
const LISTS: ProviderModelsView[] = [
  { ...CLAUDE, checked_at: NOW - 2 * 60_000, refused: ["claude-haiku-5-5"] },
  {
    ...CODEX,
    checked_at: NOW - 3 * 3_600_000,
    note: "Codex did not answer. This is its last list.",
    out_of_quota_at: NOW - 20 * 60_000,
  },
  {
    ...ANTIGRAVITY,
    provider: "offline",
    provider_name: "offline",
    cli: null,
    source: "unavailable",
    models: [],
    checked_at: null,
    note: "offline-cli is not installed.",
  },
  { ...ANTIGRAVITY, checked_at: null, source: "observed" },
];

/** The page over a daemon that answers each `provider.models` with `models`. */
function open(
  models: (
    refresh: ModelRefresh | undefined,
  ) => ProviderModelsView[] | Promise<ProviderModelsView[]>,
  status: () => ProviderStatusView[] | Promise<ProviderStatusView[]> = () => PROVIDERS,
) {
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(INIT_OK);
  vi.spyOn(yuntaClient, "call").mockImplementation((async (method: string, params: unknown) => {
    if (method === "daemon.status") return READY_STATUS;
    if (method === "provider.status") return status();
    if (method === "provider.models") return models((params as ProviderModelsParams).refresh);
    return {};
  }) as typeof yuntaClient.call);
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <ProvidersPage />
    </QueryClientProvider>,
  );
}

const card = async (name: string) => within(await screen.findByRole("region", { name }));

describe("ProvidersPage", () => {
  it("lists the models of each provider by family, with its default and when it was checked", async () => {
    open(() => LISTS);
    const claude = await card("Claude Code");
    expect(claude.getByText("Runs Opus 5.6 by default.")).toBeTruthy();
    expect(claude.getByText("Checked 2 min ago")).toBeTruthy();
    const families = claude
      .getAllByRole("term")
      .map((term) => [term.textContent, term.nextElementSibling?.textContent])
      .filter(([family]) => ["Opus", "Sonnet", "Haiku"].includes(family ?? ""));
    expect(families).toEqual([
      ["Opus", "5.6, 5.5"],
      ["Sonnet", "5.6"],
      ["Haiku", "5.5 (not allowed), 4.5"],
    ]);
    expect(screen.queryByText(/claude-opus-5-6|\bauto\b|Automatic/i)).toBeNull();
    expect(screen.queryByRole("button", { name: "Probe" })).toBeNull();
  });

  it("says why a list is not new, and why there is none", async () => {
    open(() => LISTS);
    const codex = await card("Codex");
    expect(codex.getByText("Codex did not answer. This is its last list.")).toBeTruthy();
    expect(codex.getByText("Checked 3 hours ago")).toBeTruthy();
    expect(codex.getByText("Ran out of quota 20 min ago")).toBeTruthy();
    const offline = await card("offline");
    expect(offline.getByText("offline-cli is not installed.")).toBeTruthy();
    expect(offline.getByText("Not checked yet")).toBeTruthy();
    expect(offline.queryByText(/default/)).toBeNull();
    // One that `provider.status` does not have is here too.
    const antigravity = await card("Antigravity");
    expect(antigravity.getByText("Doesn't say its default.")).toBeTruthy();
    expect(antigravity.getAllByText(/one version/)).toBeTruthy();
    expect(
      antigravity.getByText("Its CLI gives no list. These are the ones its sessions ran."),
    ).toBeTruthy();
  });

  it("looks for new models when a person asks, and keeps the list meanwhile", async () => {
    const asked: (ModelRefresh | undefined)[] = [];
    let answer: (lists: ProviderModelsView[]) => void = () => {};
    open((refresh) => {
      asked.push(refresh);
      if (refresh !== "now") return LISTS;
      return new Promise((resolve) => {
        answer = resolve;
      });
    });
    await card("Claude Code");
    await waitFor(() => expect(asked).toEqual(["never", "when_old"]));
    fireEvent.click(await screen.findByRole("button", { name: "Look for new models" }));
    expect(asked).toEqual(["never", "when_old", "now"]);
    expect(await screen.findByText("Checking…")).toBeTruthy();
    expect(screen.getByText("Runs Opus 5.6 by default.")).toBeTruthy();
    const opus = CLAUDE.models[0] as Model;
    const next = { ...opus, id: "claude-opus-5-7", name: "Opus 5.7", version: "5.7" };
    answer([
      { ...CLAUDE, checked_at: Date.now(), default_model: next.id, models: [next, opus] },
      ...LISTS.slice(1),
    ]);
    expect(await screen.findByText("Runs Opus 5.7 by default.")).toBeTruthy();
    expect(screen.getByText("Checked just now")).toBeTruthy();
  });

  it("says it could not read the models when the daemon does not give them", async () => {
    open(() => Promise.reject(new Error("no answer")));
    expect(
      await screen.findByText("Yunta could not read the models of the providers."),
    ).toBeTruthy();
    expect((await card("Codex")).getByText("/usr/bin/codex")).toBeTruthy();
  });

  it("waits for both answers before it says which providers there are", async () => {
    let resolve: (providers: ProviderStatusView[]) => void = () => {};
    const waiting = new Promise<ProviderStatusView[]>((done) => {
      resolve = done;
    });
    open(
      () => LISTS,
      () => waiting,
    );
    expect(await screen.findByLabelText("Loading providers")).toBeTruthy();
    expect(screen.queryByText("No providers registered")).toBeNull();
    expect(screen.queryByText("Codex")).toBeNull();
    resolve(PROVIDERS);
    expect(await screen.findByText("Codex")).toBeTruthy();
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
      expect(screen.getByRole("heading", { name: "Claude Code" })).toBeTruthy();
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
