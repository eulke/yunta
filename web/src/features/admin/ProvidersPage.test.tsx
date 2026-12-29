// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  DaemonStatusView,
  InitializeResult,
  Model,
  ProviderModelsParams,
  ProviderModelsView,
  ProviderPricesView,
  ProviderProbeResult,
  ProviderQuotasView,
  ProviderStatusView,
  Refresh,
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
  {
    id: "offline",
    available: false,
    binary: "offline-cli",
    loopback_ipc: false,
    hosts: [],
    issues: [
      {
        code: "provider_binary_not_found",
        message: "`offline-cli`, the binary of provider `offline`, is not on `PATH`",
        fix: "install the CLI",
      },
    ],
  },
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

const WEDNESDAY = new Date(2027, 0, 13, 12).getTime();
const HOUR = 3_600_000;

const QUOTAS: ProviderQuotasView = {
  providers: [
    {
      provider: "claude",
      provider_name: "Claude Code",
      cli: "claude",
      billing: "plan",
      read_at: WEDNESDAY - 2 * 60_000,
      windows: [
        { id: "five_hour", name: "5 hours", used_percent: 62, resets_at: WEDNESDAY + 6 * HOUR },
        { id: "seven_day", name: "Week", used_percent: 41, resets_at: WEDNESDAY + 54 * HOUR },
        { id: "fable", name: "Week, Fable", used_percent: 84, resets_at: WEDNESDAY + 54 * HOUR },
      ],
    },
    { provider: "codex", provider_name: "Codex", cli: "codex", billing: "api_key", windows: [] },
    { provider: "offline", provider_name: "offline", windows: [] },
    {
      provider: "antigravity",
      provider_name: "Antigravity",
      cli: "antigravity",
      windows: [],
      note: "Antigravity did not answer in time.",
    },
  ],
};

const RATE = {
  input: "8",
  cache_read: "0.2",
  cache_write: "10",
  cache_write_1h: "16",
  output: "40",
};
const PRICES: ProviderPricesView = {
  models: [
    {
      provider: "claude",
      provider_name: "Claude Code",
      cli: "claude",
      model: "claude-fable-5-2",
      model_name: "Fable 5.2",
      rate: RATE,
      source: "reported",
    },
    {
      provider: "codex",
      provider_name: "Codex",
      cli: "codex",
      model: "gpt-6.2-sol",
      model_name: "GPT 6.2 Sol",
      over_context: 272_000,
      rate: { ...RATE, cache_write: "5", cache_write_1h: "5" },
      source: "published",
    },
    {
      provider: "codex",
      provider_name: "Codex",
      cli: "codex",
      model: "internal-coder-2",
      model_name: "internal-coder-2",
      source: "unpriced",
    },
  ],
  updated_at: WEDNESDAY - 3 * HOUR,
  updates: true,
};

/** The page over a daemon that answers each `provider.models` with `models`. */
function open(
  models: (refresh: Refresh | undefined) => ProviderModelsView[] | Promise<ProviderModelsView[]>,
  status: () => ProviderStatusView[] | Promise<ProviderStatusView[]> = () => PROVIDERS,
  role: InitializeResult["role"] = "viewer",
) {
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...INIT_OK, role });
  vi.spyOn(yuntaClient, "call").mockImplementation((async (method: string, params: unknown) => {
    if (method === "daemon.status") return READY_STATUS;
    if (method === "provider.status") return status();
    if (method === "provider.models") return models((params as ProviderModelsParams).refresh);
    if (method === "provider.prices") return PRICES;
    if (method === "provider.quotas") return QUOTAS;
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

function answer(method: string, with_: (params: unknown) => unknown) {
  const before = vi.mocked(yuntaClient.call).getMockImplementation();
  vi.mocked(yuntaClient.call).mockImplementation((async (asked: string, params: unknown) =>
    asked === method
      ? with_(params)
      : before?.(asked as never, params as never)) as typeof yuntaClient.call);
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
    expect(offline.getByText("Not installed")).toBeTruthy();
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
    const asked: (Refresh | undefined)[] = [];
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
      if (method === "provider.prices") return { models: [], updates: true } as never;
      if (method === "provider.quotas") return { providers: [] } as never;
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
      if (method === "provider.prices") return { models: [], updates: true } as never;
      if (method === "provider.quotas") return { providers: [] } as never;
      if (method === "provider.probe") {
        probeCalls.push(params);
        if ((params as { provider: string }).provider === "claude") return answer as never;
        throw new YuntaRpcError({
          code: "forbidden",
          problem: "Probing is not permitted for this session.",
          fix: "Ask an admin to probe.",
        });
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
      "inside   exit 2",
      'fix: permissions.read.allow: ["~/corp"]',
    ]) {
      expect(screen.getByText(text, { normalizer: (s) => s })).toBeTruthy();
    }
    const verdicts = [...document.querySelectorAll<HTMLElement>(".count-signed")];
    expect(verdicts.map((it) => [it.dataset.mark, it.textContent])).toEqual([
      ["failed", `failed: ${routeIssue.message}`],
      ["done", "passed: starts inside the sandbox"],
      ["failed", "failed: the organization's helper fails inside the sandbox and works outside it"],
      ["not_started", "not run: no turn sent: a step above failed"],
    ]);
    expect(await screen.findByText("Probing is not permitted for this session.")).toBeTruthy();
    expect(screen.getByText("Ask an admin to probe.")).toBeTruthy();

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

describe("plans and prices", () => {
  beforeEach(() => {
    vi.spyOn(Date, "now").mockReturnValue(WEDNESDAY);
  });

  it("says how much of each window is used and when it starts again", async () => {
    open(() => LISTS);
    const plans = await card("Your plans");
    const windows = await plans.findAllByRole("meter");
    expect(windows.map((bar) => [bar.ariaLabel, bar.getAttribute("aria-valuetext")])).toEqual([
      ["Claude Code, 5 hours", "62% used. Resets at 18:00"],
      ["Claude Code, Week", "41% used. Resets on Friday at 18:00"],
      ["Claude Code, Week, Fable", "84% used. Resets on Friday at 18:00"],
    ]);
    expect(windows.map((bar) => bar.dataset.level)).toEqual(["clear", "clear", "near"]);
    expect(plans.getByText("Signed in with a plan").title).toBe("Read 2m ago");
    expect(plans.getByText("Billed to your API key")).toBeTruthy();
    expect(plans.getByText("Antigravity did not answer in time.")).toBeTruthy();
    expect(plans.queryByText("offline")).toBeNull();
  });

  it("asks for what it has and then for a new reading each time it opens", async () => {
    open(() => LISTS);
    await (await card("Your plans")).findAllByRole("meter");
    const asked = (method: string) =>
      vi
        .mocked(yuntaClient.call)
        .mock.calls.filter(([each]) => each === method)
        .map(([, params]) => (params as ProviderModelsParams).refresh);
    expect(asked("provider.quotas")).toEqual(["never", "when_old"]);
    expect(asked("provider.prices")).toEqual(["never", "when_old"]);
  });

  it("lists what each model costs, over a context too, and where that comes from", async () => {
    open(() => LISTS);
    const prices = await card("Prices of your models");
    const rows = (await prices.findAllByRole("row")).slice(1);
    const says = rows.map((row) => [...row.children].map((cell) => cell.textContent));
    expect(says).toEqual([
      ["Fable 5.2", "$8", "$0.20", "$10 or $16 for an hour", "$40", "Reported by Claude Code"],
      ["GPT 6.2 Sol, over 272K", "$8", "$0.20", "$5", "$40", "Published price"],
      ["internal-coder-2", "", "", "", "", "No price"],
    ]);
    expect(prices.getByText("Published prices, updated today at 09:00")).toBeTruthy();
    expect(prices.queryByRole("button", { name: /Set price/ })).toBeNull();
  });

  it("downloads the list when a person asks, and says why it could not", async () => {
    open(() => LISTS);
    answer("provider.prices", (params) =>
      (params as ProviderModelsParams).refresh === "now"
        ? { ...PRICES, problem: "the address did not answer in 30s" }
        : PRICES,
    );
    const prices = await card("Prices of your models");
    fireEvent.click(await prices.findByRole("button", { name: "Update now" }));
    expect(
      await prices.findByText("The last update failed: the address did not answer in 30s"),
    ).toBeTruthy();
    expect(prices.getByText("Published prices, updated today at 09:00")).toBeTruthy();
  });

  it("does not offer an update when the configuration turned them off", async () => {
    open(() => LISTS);
    answer("provider.prices", () => ({ ...PRICES, updated_at: null, updates: false }));
    const prices = await card("Prices of your models");
    expect(
      await prices.findByText(
        "Published prices, as they come with Yunta. The configuration turned updates off.",
      ),
    ).toBeTruthy();
    expect(prices.queryByRole("button", { name: "Update now" })).toBeNull();
  });

  it("says that the organization hides prices, rather than leave the amounts empty", async () => {
    open(() => LISTS);
    const hidden = "Your organization hides prices.";
    const prices = await card("Prices of your models");
    await prices.findAllByRole("row");
    expect(prices.queryByText(hidden)).toBeNull();
    cleanup();

    open(() => LISTS);
    // One that its CLI reports has no price to lose, so its row says nothing of it.
    const models = PRICES.models
      .filter(({ source }) => source === "reported")
      .map(({ rate: _, ...model }) => model);
    answer("provider.prices", () => ({ ...PRICES, models, hidden: true }));
    expect(await (await card("Prices of your models")).findByText(hidden)).toBeTruthy();
  });

  it("tells a model that costs nothing from a kind of token that is free", async () => {
    open(() => LISTS);
    const [first] = PRICES.models;
    const priced = (model_name: string, amounts: readonly string[]) => {
      const [input, cache_read, cache_write, cache_write_1h, output] = amounts;
      const rate = { input, cache_read, cache_write, cache_write_1h, output };
      return { ...first, model: model_name, model_name, source: "yours", rate };
    };
    answer("provider.prices", () => ({
      ...PRICES,
      models: [
        priced("Local", ["0", "0", "0", "0", "0"]),
        priced("Paid", ["3", "0.15", "0", "0", "15"]),
      ],
    }));
    const prices = await card("Prices of your models");
    const row = async (name: string) => {
      const cells = within(await prices.findByRole("row", { name: new RegExp(name) }));
      return cells.getAllByRole("cell").map((cell) => cell.textContent);
    };
    expect((await row("Local")).slice(0, 4)).toEqual(["$0", "$0", "$0", "$0"]);
    expect((await row("Paid")).slice(0, 4)).toEqual(["$3", "$0.15", "None", "$15"]);
  });

  it("writes the price a person sets in their own configuration", async () => {
    open(() => LISTS, undefined, "admin");
    answer("config.get", () => ({ scope: "person", source: "version: 1\n", revision: "rev-a" }));
    answer("config.edit", () => ({ source: "priced\n", fields: [], values: {} }));
    const prices = await card("Prices of your models");
    fireEvent.click(await prices.findByRole("button", { name: "Set price of internal-coder-2" }));
    const dialog = within(await screen.findByRole("dialog"));
    const save = dialog.getByRole<HTMLButtonElement>("button", { name: "Save price" });
    const write = (label: string, value: string) =>
      fireEvent.change(dialog.getByLabelText(`internal-coder-2: ${label}`), { target: { value } });
    write("New input", "1");
    expect(save.disabled).toBe(true);
    write("Output", "four");
    expect(dialog.getByRole("alert").textContent).toBe("Write dollars, such as 25 or 0.50.");
    expect(save.disabled).toBe(true);
    write("Output", "4");
    write("Cache read", "0.1");
    fireEvent.click(save);
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(yuntaClient.call).toHaveBeenCalledWith("config.edit", {
      scope: "person",
      source: "version: 1\n",
      edits: [
        {
          op: "set",
          path: ["prices", "models", "internal-coder-2"],
          value: { input: "$1", output: "$4", cache_read: "$0.10" },
        },
      ],
    });
    expect(yuntaClient.call).toHaveBeenCalledWith("config.save", {
      scope: "person",
      source: "priced\n",
      expected: { kind: "revision", sha256: "rev-a" },
    });
  });
});
