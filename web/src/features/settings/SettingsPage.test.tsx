// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { meterOf } from "../../components/usageCases";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { PROTOCOL_VERSION } from "../../protocol/generated";

vi.mock("../../lib/domainWasm", () => ({
  loadDomainWasm: vi.fn().mockRejectedValue(new Error("wasm unavailable in jsdom test")),
}));

import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  ConfigEdit,
  ConfigEditParams,
  ConfigField,
  ConfigForm,
  ConfigSourceView,
  DaemonStatusView,
  InitializeResult,
  MigrationPlanView,
  OrgPolicy,
  OutsidePlan,
  ProjectInitView,
  PullRequestDelivery,
} from "../../protocol/generated";
import { editedAgentProfiles, formOf, PICKER_SCRIPT, statusesOf } from "../models/pickerScript";
import {
  asWritten,
  fieldSaying,
  layerSaying,
  OUTSIDE_PLAN_PATH,
} from "../outside-plan/layerScript";
import { SettingsPage } from "./SettingsPage";
import { type SettingsScope, settingsScope } from "./sections";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
  window.sessionStorage.clear();
});

function renderSettings(scope: SettingsScope, queryClient: QueryClient, search = "") {
  const rootRoute = createRootRoute();
  const settingsRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/settings/$scope",
    component: function View() {
      return <SettingsPage scope={settingsScope(settingsRoute.useParams().scope)} />;
    },
  });
  const router = createRouter({
    routeTree: rootRoute.addChildren([settingsRoute]),
    history: createMemoryHistory({ initialEntries: [`/settings/${scope}${search}`] }),
  });

  return render(
    <ThemeProvider>
      <QueryClientProvider client={queryClient}>
        <ActiveProjectProvider>
          <RouterProvider router={router} />
        </ActiveProjectProvider>
      </QueryClientProvider>
    </ThemeProvider>,
  );
}

const NO_DELIVERY: PullRequestDelivery = {
  project: "default",
  owner: { kind: "personal" },
  connection: { kind: "no_repository" },
  source: "unset",
};

const PERSONAL = {
  owner: { kind: "personal" },
  label: "Personal",
  can_manage: true,
  projects: ["default", "shop"],
} as const;

const EMPTY_SOURCES = { can_connect: false, requires_approval: false, targets: [], accounts: [] };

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
  limits: { run: { cost: "25" } },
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
  config_yaml: "agent_profiles:\n  builder:\n    provider: claude\n",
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
const PR_TITLE: ConfigField = {
  ...BASE,
  section: "Delivery",
  path: ["forge", "title"],
  label: "Pull request title",
  description: "Template for the pull request title.",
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
const VISITS: ConfigField = {
  label: "Step visits",
  path: ["limits", "visits"],
  section: "Limits",
  kind: "number",
  description: "Limit the visits a run makes to all its steps.",
  options: [],
  effective: "3",
  rules: { min: 0, max: 4294967295, inherited: "100", zero: "Zero prevents every visit." },
};
function mountFields(
  preview: (request: ConfigEditParams) => ConfigForm | Promise<ConfigForm>,
  role: "admin" | "runner" | "project admin" = "admin",
  scope: SettingsScope = "project",
  signed: OrgPolicy = {
    max_tokens_per_run: 40_000_000,
    max_cost_per_day: "50",
    adoption_max_level: 3,
    providers_allow: ["claude"],
  },
  search = "",
  connection: "local" | "remote" = "local",
) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let disk: ConfigSourceView = { scope: "project", source: SOURCE, revision: "rev-a" };
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: connection === "local" ? ["web"] : ["web", "remote"],
    role: role === "project admin" ? "admin" : role,
    can_link_accounts: role === "admin",
    actor_id: "alice",
  });
  const call = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
    if (method === "settings.list")
      return {
        items: [
          {
            ...PERSONAL,
            ...(connection === "remote" && { owner: { kind: "server" }, label: "Server" }),
            can_manage: role === "admin",
          },
        ],
      } as never;
    if (method === "settings.get")
      return {
        ...params,
        projects: PERSONAL.projects,
        source: disk.source,
        revision: disk.revision,
      } as never;
    if (method === "settings.edit") {
      const { source, edits } = params as { source: string; edits: ConfigEdit[] };
      return (await preview({
        scope: "shared",
        source,
        ...(edits.length ? { edits } : {}),
      })) as never;
    }
    if (method === "settings.save") {
      disk = { scope: "project", source: (params as { source: string }).source, revision: "rev-b" };
      return { ok: true } as never;
    }
    if (method === "connector.delivery_provider")
      return {
        ...params,
        source: "unset",
        projects: PERSONAL.projects,
        open_runs: [],
        choices: [],
        revision: "rev-a",
      } as never;
    if (method === "project.list")
      return { items: ["default=/repos/home", "shop=/repos/shop"] } as never;
    if (method === "daemon.status") return READY_STATUS as never;
    if (method === "organization.list")
      return { can_manage: true, can_create: role === "admin", items: [] } as never;
    if (method === "connector.project_sources")
      return { can_connect: true, requires_approval: false, targets: [], accounts: [] } as never;
    if (method === "connector.delivery")
      return {
        project: (params as { project: string }).project,
        owner: { kind: "personal" },
        repository: "team/shop",
        provider: { name: "forge", title: "Forge" },
        source: "selected",
        connection: { kind: "connected" },
      } as never;
    if (method === "identity.list" || method === "bridge.list") return { items: [] } as never;
    if (method === "connector.list")
      return {
        items: [
          { description: { name: "chat", title: "Team chat" } },
          { description: { name: "tracker", title: "Issue tracker" } },
        ],
      } as never;
    if (method === "policy.status" && scope === "policy")
      return {
        active: false,
        gateway_enabled: false,
        policy: signed,
      } as never;
    if (method === "policy.save")
      return {
        active: true,
        gateway_enabled: false,
        policy: (params as { policy: unknown }).policy,
      } as never;
    if (method === "config.get")
      return ((params as { scope?: string }).scope ? disk : SAMPLE_EFFECTIVE_CONFIG) as never;
    if (method === "config.edit") return (await preview(params as ConfigEditParams)) as never;
    if (method === "config.save")
      disk = { scope: "project", source: (params as { source: string }).source, revision: "rev-b" };
    if (method === "migration.plan") return { items: [] } as never;
    if (method === "adoption.status") return null as never;
    if (method === "provider.models") return PICKER_SCRIPT.lists as never;
    if (method === "provider.status") return statusesOf() as never;
    return {} as never;
  });
  renderSettings(scope, client, search);
  return { call, client };
}

/** Gives the policy the page reads an end. */
function policyEnds(expires_at_ms: number) {
  const answers = vi.mocked(yuntaClient.call).getMockImplementation();
  vi.mocked(yuntaClient.call).mockImplementation(async (method, params) => {
    const answer = (await answers?.(method, params)) as object;
    return (
      method === "policy.status" ? { ...answer, active: true, expires_at_ms } : answer
    ) as never;
  });
}

async function sign(user: ReturnType<typeof userEvent.setup>) {
  const confirm = await screen.findByRole<HTMLButtonElement>("button", {
    name: "Sign & apply policy",
  });
  await waitFor(() => expect(confirm.disabled).toBe(false));
  await user.click(confirm);
}

describe("SettingsPage", () => {
  it("checks connector limits as the admin edits and signs only the chosen providers and stores", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
    );
    await user.click(await screen.findByText("Connector policy"));
    const save = screen.getByRole<HTMLButtonElement>("button", { name: /Save signed policy/ });
    expect(save.disabled).toBe(true);
    await user.click(screen.getByRole("switch", { name: "Require approval from another person" }));
    const days = screen.getByLabelText<HTMLInputElement>("Reconnect after (days)");
    for (const value of ["0", "-1", "1.5", "1e2", "4294967296"]) {
      fireEvent.change(days, { target: { value } });
      expect(days.value).toBe(value);
      expect(days.getAttribute("aria-invalid")).toBe("true");
      expect(save.disabled).toBe(true);
    }
    fireEvent.change(days, { target: { value: "30" } });
    expect(save.disabled).toBe(false);
    expect(screen.queryByRole("button", { name: /validate/i })).toBeNull();
    for (const [name, item] of [
      ["Allowed connectors", "Team chat"],
      ["Allowed credential stores", "AWS Secrets Manager"],
    ] as const) {
      const group = within(await screen.findByRole("group", { name }));
      await user.click(group.getByRole("radio", { name: "Selected" }));
      const checkbox = group.getByRole("checkbox", { name: item });
      await user.click(checkbox);
      expect(save.disabled).toBe(false);
      await user.click(checkbox);
      expect(group.getByRole("alert")).toBeTruthy();
      expect(save.disabled).toBe(true);
      await user.click(checkbox);
      expect(save.disabled).toBe(false);
    }
    await user.click(screen.getByRole("switch", { name: "Require specific projects or teams" }));
    expect(call).not.toHaveBeenCalledWith("policy.save", expect.anything());
    await user.click(save);
    expect(await screen.findByText(/Connections outside its limits pause/)).toBeTruthy();
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          max_tokens_per_run: 40_000_000,
          max_cost_per_day: "50",
          adoption_max_level: 3,
          providers_allow: ["claude"],
          connectors: {
            require_approval: true,
            forbid_all_projects: true,
            max_credential_age_days: 30,
            providers_allow: ["chat"],
            stores_allow: ["aws_secrets_manager"],
          },
        },
      }),
    );
    expect(await screen.findByText("Signed server policy activated.")).toBeTruthy();
    expect(save.disabled).toBe(true);
    expect(screen.getByRole("checkbox", { name: "Team chat", checked: true })).toBeTruthy();
    expect(days.value).toBe("30");
  });
  it("removes connector limits only by choice and preserves other signed restrictions", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      {
        connectors: {
          providers_allow: ["tracker", "chat"],
          stores_allow: ["vault", "additional_store"],
          max_credential_age_days: 90,
          require_approval: true,
        },
        models_allow: ["claude/*"],
      },
    );
    await user.click(await screen.findByText("Connector policy"));
    const days = screen.getByLabelText<HTMLInputElement>("Reconnect after (days)");
    expect(days.value).toBe("90");
    await user.clear(days);
    const providers = within(await screen.findByRole("group", { name: "Allowed connectors" }));
    expect(providers.getByRole("checkbox", { name: "Issue tracker", checked: true })).toBeTruthy();
    await user.click(providers.getByRole("radio", { name: "All" }));
    await user.click(screen.getByRole("button", { name: /Save signed policy/ }));
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          models_allow: ["claude/*"],
          connectors: {
            require_approval: true,
            providers_allow: [],
            stores_allow: ["vault", "additional_store"],
            max_credential_age_days: null,
          },
        },
      }),
    );
  });
  it("loads connector names on demand and keeps entries missing from the host after a retry", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      { connectors: { providers_allow: ["other", "tracker"] } },
    );
    const answer = call.getMockImplementation();
    let unavailable = true;
    call.mockImplementation(async (method, params) => {
      if (method === "connector.list" && unavailable) {
        unavailable = false;
        throw new Error("Host unavailable");
      }
      return answer?.(method, params) as never;
    });
    const summary = await screen.findByText("Connector policy");
    expect(call.mock.calls.some(([method]) => method === "connector.list")).toBe(false);
    await user.click(summary);
    await user.click(await screen.findByRole("button", { name: "Retry loading connectors" }));
    await user.click(await screen.findByRole("checkbox", { name: "Team chat" }));
    await user.click(screen.getByRole("button", { name: /Save signed policy/ }));
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: { connectors: { providers_allow: ["other", "tracker", "chat"] } },
      }),
    );
  });
  it("adds a reconnect schedule without setting limits on providers or stores", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      { connectors: { require_approval: true } },
    );
    await user.click(await screen.findByText("Connector policy"));
    await user.type(screen.getByLabelText("Reconnect after (days)"), "7");
    await user.click(screen.getByRole("button", { name: /Save signed policy/ }));
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: { connectors: { require_approval: true, max_credential_age_days: 7 } },
      }),
    );
  });
  it("signs limits in dollars and in tokens, and no limit for an empty one", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
    );
    const day = await screen.findByLabelText<HTMLInputElement>("Each day: Cost");
    const run = screen.getByLabelText<HTMLInputElement>("Each run, at most: Tokens");
    expect([day.value, run.value]).toEqual(["50", "40M"]);
    expect(screen.getByLabelText<HTMLInputElement>("Each month: Cost").placeholder).toBe(
      "No limit",
    );
    const save = screen.getByRole<HTMLButtonElement>("button", { name: /Save signed policy/ });
    fireEvent.click(screen.getByRole("radio", { name: /Level 2/ }));
    for (const raw of ["1e3", "1.", "-19", "0", "9007199254740993"]) {
      fireEvent.change(day, { target: { value: raw } });
      expect(day.value).toBe(raw);
      expect(day.getAttribute("aria-invalid")).toBe("true");
      expect(save.disabled).toBe(true);
    }
    fireEvent.change(day, { target: { value: "0.50" } });
    fireEvent.change(run, { target: { value: "12.5" } });
    fireEvent.click(save);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.change(run, { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Each month: Tokens"), { target: { value: "1.5B" } });
    fireEvent.click(save);
    const confirm = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Sign & apply policy",
    });
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fireEvent.click(confirm);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          max_cost_per_day: "0.5",
          max_tokens_per_month: 1_500_000_000,
          adoption_max_level: 2,
          providers_allow: ["claude"],
        },
      }),
    );
  });
  it("saves a policy that ended again with nothing changed in it", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
    );
    policyEnds(Date.now() - 60_000);
    const ended = await screen.findByText(/Nothing starts until you save it again/);
    const save = screen.getByRole<HTMLButtonElement>("button", { name: /Save signed policy/ });
    await user.click(save);
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          max_tokens_per_run: 40_000_000,
          max_cost_per_day: "50",
          adoption_max_level: 3,
          providers_allow: ["claude"],
        },
      }),
    );
    await waitFor(() => expect(ended.isConnected).toBe(false));
    expect(save.disabled).toBe(true);
  });
  it("says when a policy ends, and who can save one that ended", async () => {
    const show = ({ source }: ConfigEditParams) => ({ source, fields: [], values: {} });
    mountFields(show, "runner", "policy");
    policyEnds(Date.now() - 60_000);
    expect(
      await screen.findByText(/Nothing starts until an administrator saves it again/),
    ).toBeTruthy();
    cleanup();
    mountFields(show, "admin", "policy");
    policyEnds(Date.now() + 60_000);
    expect(await screen.findByText(/^Ends .*at \d\d:\d\d\./)).toBeTruthy();
  });
  it("shows the project closest to the limit of a day, and the one closest to that of a month", async () => {
    mountFields(({ source }) => ({ source, fields: [], values: {} }), "admin", "policy");
    const answers = vi.mocked(yuntaClient.call).getMockImplementation();
    vi.mocked(yuntaClient.call).mockImplementation(async (method, params) => {
      const answer = (await answers?.(method, params)) as object;
      return method === "policy.status"
        ? ({
            ...answer,
            today: { project: "shop", meter: meterOf("working") },
            this_month: { project: "billing", meter: meterOf("near") },
          } as never)
        : (answer as never);
    });
    const today = await screen.findByRole("meter", { name: "shop today" });
    expect(today.getAttribute("aria-valuetext")).toBe(meterOf("working").reader);
    expect(screen.getByRole("meter", { name: "billing this month" })).toBeTruthy();
    const says = screen.getAllByText(/of it in progress/).map((each) => each.textContent);
    expect(says).toEqual([
      "shop used $11.14 of $25 today, $2.64 of it in progress",
      "billing used $22.31 of $25 this month, $5.56 of it in progress",
    ]);
  });
  it("has no field in dollars for who may not see prices, and says why", async () => {
    mountFields(({ source }) => ({ source, fields: [], values: {} }), "runner", "policy");
    const answers = vi.mocked(yuntaClient.call).getMockImplementation();
    vi.mocked(yuntaClient.call).mockImplementation(async (method, params) => {
      const answer = (await answers?.(method, params)) as object;
      return (method === "policy.status" ? { ...answer, prices_hidden: true } : answer) as never;
    });
    const run = await screen.findByLabelText<HTMLInputElement>("Each run, at most: Tokens");
    expect(run.value).toBe("40M");
    expect(screen.queryByLabelText(/: Cost$/)).toBeNull();
    expect(screen.getByText("Your organization hides prices.")).toBeTruthy();
  });
  it("signs all, some or none of the models of each provider, and shows what it signed", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      { adoption_max_level: 3, providers_allow: [], models_allow: ["codex/gpt-9", "claude/*"] },
    );
    const of = async (provider: string) =>
      within(await screen.findByRole("group", { name: provider }));
    const picked = async (provider: string) =>
      (await of(provider)).getAllByRole<HTMLInputElement>("radio").find(({ checked }) => checked)
        ?.labels?.[0]?.textContent;
    const checked = async (provider: string) =>
      (await of(provider))
        .queryAllByRole<HTMLInputElement>("checkbox")
        .filter((box) => box.checked)
        .map((box) => box.labels?.[0]?.textContent?.trim());
    expect(await picked("Claude Code")).toBe("All");
    expect(await picked("Codex")).toBe("Some");
    expect(await checked("Codex")).toEqual(["GPT 9 not in its list"]);
    expect(await picked("Antigravity")).toBe("None");

    const save = screen.getByRole<HTMLButtonElement>("button", { name: /Save signed policy/ });
    expect(save.disabled).toBe(true);
    await user.click((await of("Codex")).getByRole("checkbox", { name: /GPT 9/ }));
    expect(screen.getByRole("alert").textContent).toBe("Choose a model of Codex, or None.");
    expect(save.disabled).toBe(true);
    await user.click((await of("Codex")).getByRole("checkbox", { name: "GPT 6.3 Astra" }));
    expect(screen.queryByRole("alert")).toBeNull();
    await user.click((await of("Claude Code")).getByRole("radio", { name: "Some" }));
    expect(await checked("Claude Code")).toEqual([
      "Opus 5.6",
      "Opus 5.5",
      "Sonnet 5.6",
      "Haiku 5.5",
      "Haiku 4.5",
    ]);
    for (const name of ["Haiku 5.5", "Opus 5.5", "Haiku 4.5"]) {
      await user.click((await of("Claude Code")).getByRole("checkbox", { name }));
    }
    await user.click(save);
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          adoption_max_level: 3,
          providers_allow: [],
          models_allow: [
            "claude/claude-opus-5-6",
            "claude/claude-sonnet-5-6",
            "codex/gpt-6.3-astra",
          ],
        },
      }),
    );
    expect(await screen.findByText("Signed server policy activated.")).toBeTruthy();
    expect(await checked("Claude Code")).toEqual(["Opus 5.6", "Sonnet 5.6"]);
    expect(await checked("Codex")).toEqual(["GPT 6.3 Astra"]);
    expect(save.disabled, "what was signed is what is on screen").toBe(true);
  });
  it("shows a family of a policy on its own row, with its versions locked until it is taken out", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      { providers_allow: [], models_allow: ["claude/opus", "codex/*"] },
    );
    const claude = within(await screen.findByRole("group", { name: "Claude Code" }));
    const box = (name: string) => claude.getByRole<HTMLInputElement>("checkbox", { name });
    expect(box("Every Opus new versions too").checked).toBe(true);
    for (const version of ["Opus 5.6", "Opus 5.5"]) {
      expect([box(version).checked, box(version).disabled], version).toEqual([true, true]);
    }
    await user.click(box("Sonnet 5.6"));
    await user.click(box("Every Opus new versions too"));
    expect([box("Opus 5.6").checked, box("Opus 5.6").disabled]).toEqual([false, false]);
    await user.click(box("Opus 5.6"));
    await user.click(screen.getByRole("button", { name: /Save signed policy/ }));
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: {
          providers_allow: [],
          models_allow: ["codex/*", "claude/claude-sonnet-5-6", "claude/claude-opus-5-6"],
        },
      }),
    );
  });
  it("shows the entries of a policy that no provider here matches, and takes them out one by one", async () => {
    const user = userEvent.setup();
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "policy",
      { providers_allow: ["claude", "codex", "antigravity", "lab"], models_allow: [] },
    );
    const other = await screen.findByRole("group", { name: "Not found here" });
    const lab = within(other).getByRole<HTMLInputElement>("checkbox", { name: /lab/ });
    expect(lab.checked).toBe(true);
    await user.click(lab);
    await user.click(screen.getByRole("button", { name: /Save signed policy/ }));
    await sign(user);
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("policy.save", {
        policy: { providers_allow: [], models_allow: [] },
      }),
    );
  });
  it("keeps incomplete numbers dirty across navigation until the user corrects or resets them", async () => {
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${SOURCE}# reset` : source,
      fields: [VISITS, BASE],
      values: edits ? {} : { limits: { visits: 3 } },
    }));
    const input = await screen.findByLabelText<HTMLInputElement>("Step visits");
    for (const raw of ["-", "", "1e3", "1.9", "4294967296", "9007199254740993"]) {
      fireEvent.change(input, { target: { value: raw } });
      expect(input.value).toBe(raw);
      expect(input.getAttribute("aria-invalid")).toBe("true");
      expect(screen.getByText("unsaved")).toBeTruthy();
      for (const name of ["Save", "Advanced YAML", "Review changes"]) {
        expect(screen.getByRole<HTMLButtonElement>("button", { name }).disabled).toBe(true);
      }
    }
    fireEvent.change(input, { target: { value: "-" } });
    await userEvent.click(screen.getByRole("tab", { name: "General" }));
    await userEvent.click(screen.getByRole("link", { name: "This computer" }));
    await screen.findByRole("dialog", { name: /Discard unsaved/ });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    fireEvent.click(await screen.findByRole("button", { name: "Fix Step visits" }));
    const restored = await screen.findByLabelText<HTMLInputElement>("Step visits");
    expect(restored.value).toBe("-");
    expect(document.activeElement).toBe(restored);
    expect(call).not.toHaveBeenCalledWith(
      "config.edit",
      expect.objectContaining({ edits: expect.anything() }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Use default · Step visits" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith("config.edit", {
        scope: "project",
        project: "default",
        source: SOURCE,
        edits: [{ op: "unset", path: VISITS.path }],
      }),
    );
    expect(screen.getByLabelText<HTMLInputElement>("Step visits").value).toBe("");
    expect(screen.getByText(/Zero prevents every visit/)).toBeTruthy();
  });
  it("checks unknown numbers without losing masked or unrelated values", async () => {
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${SOURCE}# checked` : source,
      fields: [BASE],
      values: { future: { retries: 3, headers: { token: "hidden" }, extra: true } },
    }));
    fireEvent.click(await screen.findByRole("button", { name: "Other settings" }));
    fireEvent.click(screen.getByText("future"));
    fireEvent.click(screen.getByText("headers"));
    expect(screen.getByLabelText<HTMLInputElement>("token").type).toBe("password");
    const input = screen.getByLabelText<HTMLInputElement>("retries");
    fireEvent.change(input, { target: { value: "-" } });
    expect(input.value).toBe("-");
    expect(input.getAttribute("aria-invalid")).toBe("true");
    await userEvent.click(screen.getByRole("tab", { name: "General" }));
    fireEvent.click(screen.getByRole("button", { name: "Fix retries" }));
    expect(screen.getByLabelText<HTMLInputElement>("retries").value).toBe("-");
    fireEvent.change(screen.getByLabelText("retries"), { target: { value: "0" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: ["future", "retries"], value: 0 }],
        }),
      ),
    );
  });
  it("links a rejected edit to its field and retains the daemon detail", async () => {
    mountFields(({ source, edits }) => {
      if (edits)
        throw new YuntaRpcError({
          code: "invalid",
          rule: "config_edit",
          problem: "Invalid branch on line 2",
          data: { path: BASE.path },
        });
      return { source, fields: [BASE], values: {} };
    });
    const input = await screen.findByLabelText("Base branch");
    fireEvent.change(input, { target: { value: "bad" } });
    await waitFor(() => expect(input.getAttribute("aria-invalid")).toBe("true"));
    const descriptions = input
      .getAttribute("aria-describedby")
      ?.split(" ")
      .map((id) => document.getElementById(id)?.textContent)
      .join(" ");
    expect(descriptions).toContain("Invalid branch on line 2");
    expect(screen.getByText("config_edit").closest("details")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Undo pending edits" }));
    expect(input.getAttribute("aria-invalid")).not.toBe("true");
  });
  it("groups settings links and switches pages only when a link is activated", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [BASE], values: {} }),
      "admin",
      "access",
    );
    const user = userEvent.setup();
    const navigation = within(await screen.findByRole("navigation", { name: "Settings" }));
    await navigation.findByRole("link", { name: "Server policy" });
    expect(navigation.getAllByRole("heading").map((heading) => heading.textContent)).toEqual([
      "Configuration",
      "Integrations",
      "Preferences",
      "Administration",
    ]);
    expect(
      navigation.getAllByRole("link").map((link) => link.getAttribute("href")?.split("?")[0]),
    ).toEqual([
      "/settings/projects",
      "/settings/execution",
      "/settings/delivery",
      "/settings/connectors",
      "/settings/accounts",
      "/settings/person",
      "/settings/access",
      "/settings/appearance",
      "/settings/policy",
    ]);
    const current = navigation.getByRole("link", { name: "Connection & access" });
    current.focus();
    await user.tab();
    expect(document.activeElement).toBe(navigation.getByRole("link", { name: "Appearance" }));
    expect(current.getAttribute("aria-current")).toBe("page");
    expect(screen.getByText("alice")).toBeTruthy();
    await user.keyboard("{Enter}");
    expect(await screen.findByRole("heading", { name: "Appearance" })).toBeTruthy();
    expect(screen.getByLabelText("Theme")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("config.get", expect.anything());
    expect(call).toHaveBeenCalledWith("organization.list", {});
    expect(call).not.toHaveBeenCalledWith("identity.list", expect.anything());
    expect(navigation.getByRole("link", { name: "This computer" }).getAttribute("href")).toBe(
      "/settings/person",
    );
    await user.click(navigation.getByRole("link", { name: "Projects" }));
    await user.click(await screen.findByRole("link", { name: /home/ }));
    expect(navigation.getByRole("link", { name: "Projects" }).getAttribute("aria-current")).toBe(
      "page",
    );
    await screen.findByLabelText("Base branch");
    expect(screen.queryByLabelText("Theme")).toBeNull();
    expect(current.getAttribute("aria-current")).toBeNull();
  });
  it("keeps the host's private settings out of a remote administrator's menu and direct links", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "person",
      undefined,
      "",
      "remote",
    );
    await screen.findByText("Open Yunta locally to manage private settings.");
    const navigation = within(screen.getByRole("navigation", { name: "Settings" }));
    expect(navigation.queryByRole("link", { name: "This computer" })).toBeNull();
    expect(call.mock.calls.some(([method]) => method === "config.get")).toBe(false);
  });
  it.each(["admin", "runner"] as const)(
    "opens the requested organization's connectors and keeps standalone projects reachable for a %s",
    async (role) => {
      const { call } = mountFields(
        ({ source }) => ({ source, fields: [], values: {} }),
        role,
        "connectors",
        undefined,
        "?organization=studio",
      );
      const respond = call.getMockImplementation();
      call.mockImplementation(async (method, params) =>
        method === "connector.list"
          ? ({
              ...params,
              items: [],
              organizations: [{ id: "studio", name: "Studio" }],
              supported: true,
              can_install: role === "admin",
            } as never)
          : ((await respond?.(method, params)) as never),
      );
      const select = await screen.findByLabelText<HTMLSelectElement>("Organization");
      expect(select.value).toBe("studio");
      expect(call).toHaveBeenCalledWith(
        "connector.list",
        { organization: "studio" },
        expect.anything(),
      );
      await userEvent.selectOptions(select, "");
      await waitFor(() =>
        expect(screen.getByLabelText<HTMLSelectElement>("Organization").value).toBe(""),
      );
      expect(call).toHaveBeenCalledWith("connector.list", {}, expect.anything());
    },
  );
  it("does not present the default connector list as a forbidden organization", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "runner",
      "connectors",
      undefined,
      "?organization=missing",
    );
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) =>
      method === "connector.list"
        ? ({ items: [], organizations: [], supported: true } as never)
        : ((await respond?.(method, params)) as never),
    );
    const back = await screen.findByRole("button", { name: "Back to available connectors" });
    expect(screen.queryByRole("button", { name: "Refresh connectors" })).toBeNull();
    await userEvent.click(back);
    await screen.findByRole("button", { name: "Refresh connectors" });
  });
  it("links the connector list to the owner's pull request settings", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "runner",
      "connectors",
    );
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) =>
      method === "connector.list"
        ? ({ items: [], organizations: [], supported: true } as never)
        : ((await respond?.(method, params)) as never),
    );
    const link = await screen.findByRole("link", { name: "Pull request settings" });
    expect(link.getAttribute("href")).toBe("/settings/delivery?owner=personal");
    await userEvent.click(link);
    await screen.findByText(/An administrator manages shared settings/);
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
  });
  it("keeps server policy reachable without an organization", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "access",
    );
    expect((await screen.findByRole("link", { name: "Server policy" })).getAttribute("href")).toBe(
      "/settings/policy",
    );
    expect(screen.queryByRole("link", { name: "Organization" })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("team.list", expect.anything());
  });
  it.each(["runner", "project admin"] as const)(
    "keeps organization management private for a %s with a stale grant",
    async (role) => {
      const { call } = mountFields(
        ({ source }) => ({ source, fields: [], values: {} }),
        role,
        "organization",
      );
      const respond = call.getMockImplementation();
      call.mockImplementation(async (method, params) =>
        method === "organization.list"
          ? ({
              can_create: false,
              can_manage: true,
              managed_ids: ["deleted"],
              items: [{ id: "other", name: "An organization" }],
            } as never)
          : ((await respond?.(method, params)) as never),
      );
      await screen.findByRole("link", { name: "View workspaces" });
      expect(screen.queryByRole("link", { name: "Organization" })).toBeNull();
      expect(screen.queryByRole("button", { name: "New organization" })).toBeNull();
      expect(call).not.toHaveBeenCalledWith("team.list", expect.anything());
      expect(call).not.toHaveBeenCalledWith("policy.status", expect.anything());
      await userEvent.click(screen.getByRole("link", { name: "Connection & access" }));
      await screen.findByRole("heading", { name: "Connection & access" });
      expect(screen.queryByRole("link", { name: "Server policy" })).toBeNull();
    },
  );
  it("shows Organization only for a managed organization that still exists", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "runner",
      "access",
    );
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) =>
      method === "organization.list"
        ? ({
            can_create: false,
            can_manage: true,
            managed_ids: ["studio"],
            items: [{ id: "studio", name: "Studio", owners: ["alice"], projects: [] }],
          } as never)
        : ((await respond?.(method, params)) as never),
    );
    await userEvent.click(await screen.findByRole("link", { name: "Organization" }));
    await screen.findByRole("button", { name: "Edit organization Studio" });
    expect(screen.queryByRole("button", { name: "New organization" })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("policy.status", expect.anything());
  });
  it("keeps the first organization setup focused on creation", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "organization",
    );
    await screen.findByRole("button", { name: "New organization" });
    expect(screen.queryByRole("link", { name: "Organization" })).toBeNull();
    expect(screen.queryByRole("region", { name: "Teams" })).toBeNull();
    expect(screen.queryByRole("link", { name: "Manage linked accounts" })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("team.list", expect.anything());
    expect(call).not.toHaveBeenCalledWith("policy.status", expect.anything());
  });
  it("opens linked accounts from organization settings without loading accounts there", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "organization",
    );
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) =>
      method === "organization.list"
        ? ({
            can_create: true,
            can_manage: true,
            items: [{ id: "studio", name: "Studio", owners: [], projects: [] }],
          } as never)
        : ((await respond?.(method, params)) as never),
    );
    const link = await screen.findByRole("link", { name: "Manage linked accounts" });
    expect(call).not.toHaveBeenCalledWith("identity.list", expect.anything());
    expect(screen.queryByRole("region", { name: "Linked accounts" })).toBeNull();
    await userEvent.click(link);
    expect(await screen.findByRole("button", { name: "Link account" })).toBeTruthy();
    expect(call).toHaveBeenCalledWith("identity.list", {});
    expect(screen.queryByRole("region", { name: "Organizations" })).toBeNull();
  });
  it.each(["runner", "project admin"] as const)(
    "keeps linked accounts private for a %s, even through a direct link",
    async (role) => {
      const { call } = mountFields(
        ({ source }) => ({ source, fields: [], values: {} }),
        role,
        "accounts",
      );
      await screen.findByText("A server admin can link an account for you.");
      expect(screen.queryByRole("link", { name: "Linked accounts" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Link account" })).toBeNull();
      expect(call).not.toHaveBeenCalledWith("identity.list", expect.anything());
    },
  );
  it("keeps browser preferences available while maintenance blocks changes on the host", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, fields: [], values: {} }),
      "admin",
      "accounts",
    );
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) => {
      if (method === "daemon.status")
        return { ...READY_STATUS, maintenance_reason: "Applying migrations" } as never;
      return (await respond?.(method, params)) as never;
    });
    await screen.findByText("Applying migrations");
    expect(call).not.toHaveBeenCalledWith("identity.list", expect.anything());
    await userEvent.click(screen.getByRole("link", { name: "Appearance" }));
    expect(await screen.findByLabelText("Density")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
  });
  it.each(["execution", "delivery"] as const)(
    "opens shared %s independently of the active checkout",
    async (scope) => {
      window.localStorage.setItem("yunta.web.activeProject", "shop");
      const { call } = mountFields(
        ({ source }) => ({ source, fields: [PR_TITLE], values: {} }),
        "admin",
        scope,
      );
      await screen.findByLabelText(scope === "delivery" ? "Pull request title" : "Search settings");
      expect(screen.queryByLabelText("Settings for")).toBeNull();
      expect(screen.getByText(/All personal projects/)).toBeTruthy();
      expect(call).toHaveBeenCalledWith(
        "settings.get",
        { owner: PERSONAL.owner },
        expect.anything(),
      );
      const methods = call.mock.calls.map(([method]) => method);
      expect(methods).not.toContain("connector.delivery");
      expect(methods).not.toContain("config.get");
      expect(methods).not.toContain("project.list");
    },
  );
  it("keeps an unsaved owner draft when a change affects the projects under review", async () => {
    const { client, call } = mountFields(
      ({ source, edits }) => ({
        source: edits ? "forge:\n  title: Release\n" : source,
        fields: [PR_TITLE],
        values: edits ? { forge: { title: "Release" } } : {},
      }),
      "admin",
      "delivery",
    );
    const input = await screen.findByLabelText<HTMLInputElement>("Pull request title");
    fireEvent.change(input, { target: { value: "Release" } });
    const save = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Save for Personal",
    });
    await waitFor(() => expect(save.disabled).toBe(false));
    client.setQueryData(["settings", "get", PERSONAL.owner], {
      owner: PERSONAL.owner,
      source: SOURCE,
      revision: "rev-b",
      projects: ["default"],
    });
    await waitFor(() => expect(save.disabled).toBe(true));
    expect(screen.getByLabelText<HTMLInputElement>("Pull request title").value).toBe("Release");
    expect(screen.queryByRole("button", { name: /Overwrite/ })).toBeNull();
    expect(call).not.toHaveBeenCalledWith("settings.save", expect.anything());
  });
  it.each(["project", "person"] as const)(
    "edits %s delivery exceptions in place, reviews their scope and guards navigation",
    async (scope) => {
      const updated = `${SOURCE}forge:\n  title: Release\n`;
      const { call } = mountFields(
        ({ source, edits }) => ({
          source: edits ? updated : source,
          fields: [BASE, PR_TITLE],
          values: {
            forge: {
              connector: "example",
              remote: "upstream",
              ...(edits ? { title: "Release" } : {}),
            },
          },
        }),
        "admin",
        scope,
      );
      await screen.findByLabelText("Base branch");
      expect(screen.queryByRole("button", { name: "Delivery" })).toBeNull();
      expect(screen.queryByRole("button", { name: "Other settings" })).toBeNull();
      fireEvent.change(screen.getByLabelText("Search settings"), {
        target: { value: "pull request title" },
      });
      const input = await screen.findByLabelText<HTMLInputElement>("Pull request title");
      expect(screen.queryByLabelText("Settings for")).toBeNull();
      expect(screen.queryByRole("textbox", { name: "Repository" })).toBeNull();
      expect(screen.queryByLabelText("Base branch")).toBeNull();
      fireEvent.change(input, { target: { value: "Release" } });
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith("config.edit", {
          scope,
          ...(scope === "project" ? { project: "default" } : {}),
          source: SOURCE,
          edits: [{ op: "set", path: PR_TITLE.path, value: "Release" }],
        }),
      );
      const review = screen.getByRole<HTMLButtonElement>("button", { name: "Review changes" });
      await waitFor(() => expect(review.disabled).toBe(false));
      await userEvent.click(review);
      const dialog = within(await screen.findByRole("dialog", { name: "Review changes" }));
      expect(dialog.getByText("Pull request title")).toBeTruthy();
      await userEvent.click(dialog.getByRole("button", { name: "Back to settings" }));
      await userEvent.click(screen.getByRole("link", { name: "Delivery" }));
      await screen.findByText("Discard unsaved changes?");
      await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
      expect(input.value).toBe("Release");
      await userEvent.click(screen.getByRole("link", { name: "Appearance" }));
      await screen.findByText("Discard unsaved changes?");
      await userEvent.click(screen.getByRole("button", { name: "Cancel" }));
      await userEvent.click(screen.getByRole("button", { name: "Save" }));
      await screen.findByText("Configuration saved.");
      expect(call).toHaveBeenCalledWith("config.save", {
        scope,
        ...(scope === "project" ? { project: "default" } : {}),
        source: updated,
        expected: { kind: "revision", sha256: "rev-a" },
      });
      await userEvent.click(screen.getByRole("link", { name: "Appearance" }));
      await screen.findByRole("heading", { name: "Appearance" });
    },
  );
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
        project: "default",
        source: SOURCE,
        edits: [{ op: "set", path: BRANCH.path, value: "fix" }],
      }),
    );
    expect(call).toHaveBeenCalledWith(
      "workspace.preview",
      expect.objectContaining({ config: expect.objectContaining({ branch: { template: "fix" } }) }),
    );
    expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Review changes" }));
    const review = within(await screen.findByRole("dialog", { name: "Review changes" }));
    expect(review.getByText("Branch template")).toBeTruthy();
    expect(review.getByText("Default")).toBeTruthy();
    expect(review.getByText("fix")).toBeTruthy();
    expect(review.queryByText(/branch: fix/)).toBeNull();
    fireEvent.click(review.getByRole("button", { name: "Show YAML changes" }));
    expect(await review.findByText(/branch: fix/)).toBeTruthy();
    fireEvent.click(review.getByRole("button", { name: "Back to settings" }));
    expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    expect(
      (screen.getByLabelText("project configuration YAML") as HTMLTextAreaElement).value,
    ).toEqual(updated);
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await screen.findByText("Configuration saved.");
    expect(call).toHaveBeenCalledWith("config.save", {
      scope: "project",
      project: "default",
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
    await userEvent.click(screen.getByRole("tab", { name: "Commands" }));
    expect(await screen.findByText(/Invalid base branch/)).toBeTruthy();
    await userEvent.click(screen.getByRole("tab", { name: "General" }));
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
  describe("the profiles of the project", () => {
    /** A daemon whose drafts write profiles, or that refuses the edits `refuses` finds wrong. */
    const mountAgentProfiles = (
      profiles: Record<string, unknown>,
      refuses: (edits: ConfigEdit[]) => string[] | undefined = () => undefined,
      { search = "?project=default", role }: { search?: string; role?: "admin" | "runner" } = {},
    ) => {
      let written = profiles;
      let drafts = 0;
      const preview = ({ source, edits = [] }: ConfigEditParams): ConfigForm => {
        const path = refuses(edits);
        if (path)
          throw new YuntaRpcError({
            code: "invalid",
            rule: "config_edit",
            problem: "This model is not allowed",
            data: { path },
          });
        if (edits.length > 0) {
          written = editedAgentProfiles(written, edits);
          drafts += 1;
        }
        const form = formOf({}, written);
        return {
          ...form,
          source: drafts ? `${SOURCE}# draft ${drafts}\n` : source,
          fields: [BASE],
        };
      };
      return mountFields(preview, role, "project", undefined, search);
    };
    const button = (name: string | RegExp) =>
      screen.getByRole<HTMLButtonElement>("button", { name });
    const openAgentProfiles = async () =>
      userEvent.click(await screen.findByRole("tab", { name: "Agents" }));
    const takingTheDraft = ["Save", "Review changes"];

    it("change with one edit for each key, whatever their name has in it", async () => {
      const { call } = mountAgentProfiles({
        "code.review": { provider: "claude", model: "sonnet" },
      });
      await openAgentProfiles();
      await userEvent.click(
        await screen.findByRole("button", { name: /^Model for code.review: / }),
      );
      await userEvent.click(await screen.findByRole("radio", { name: /^Opus/ }));
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith(
          "config.edit",
          expect.objectContaining({
            edits: [{ op: "set", path: ["agent_profiles", "code.review", "model"], value: "opus" }],
          }),
        ),
      );
      expect(button(/^Model for code.review: Latest Opus/)).toBeTruthy();
    });

    it("are saved with the one being added, once it has a name and a model", async () => {
      const { call } = mountAgentProfiles({ builder: { provider: "claude", model: "opus" } });
      await openAgentProfiles();
      await userEvent.click(button("Add agent profile"));
      await userEvent.keyboard("docs");
      expect(screen.getByText("unsaved")).toBeTruthy();
      for (const name of takingTheDraft) expect(button(name).disabled).toBe(true);
      expect(screen.getByText(/needs a name and a model/)).toBeTruthy();

      // Another category does not drop it.
      await userEvent.click(screen.getByRole("tab", { name: "General" }));
      await userEvent.click(screen.getByRole("tab", { name: "Agents" }));
      const name = screen.getByRole<HTMLInputElement>("textbox", { name: "Profile name" });
      expect(name.value).toBe("docs");
      await userEvent.type(name, "{Enter}");
      await userEvent.click(await screen.findByRole("radio", { name: /^Sonnet/ }));
      await userEvent.keyboard("{Enter}");
      expect(call).not.toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: expect.anything() }),
      );
      await userEvent.click(button("Save"));
      await screen.findByText("Configuration saved.");
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [
            {
              op: "set",
              path: ["agent_profiles", "docs"],
              value: { provider: "claude", model: "sonnet" },
            },
          ],
        }),
      );
      expect(call).toHaveBeenCalledWith("config.save", {
        scope: "project",
        project: "default",
        source: `${SOURCE}# draft 1\n`,
        expected: { kind: "revision", sha256: "rev-a" },
      });
    });

    it("go back to the draft when the daemon refuses a model, which it points at", async () => {
      const { call } = mountAgentProfiles(
        { builder: { provider: "claude", model: "opus" } },
        (edits) => (edits.length > 0 ? ["agent_profiles", "builder", "model"] : undefined),
      );
      await openAgentProfiles();
      await userEvent.click(await screen.findByRole("button", { name: /^Model for builder: / }));
      await userEvent.click(await screen.findByRole("radio", { name: /^Sonnet/ }));
      await userEvent.keyboard("{Escape}");
      expect(await screen.findByText("This model is not allowed")).toBeTruthy();
      await userEvent.click(screen.getByRole("tab", { name: "General" }));
      await userEvent.click(button("Fix model"));
      expect(document.activeElement).toBe(button(/^Model for builder: Latest Sonnet/));
      await userEvent.click(button("Undo pending edits"));
      expect(button(/^Model for builder: Latest Opus/)).toBeTruthy();
      expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    });

    it("lose the one being added when the person discards the draft", async () => {
      mountAgentProfiles({ builder: { provider: "claude", model: "opus" } });
      await openAgentProfiles();
      await userEvent.click(button("Add agent profile"));
      await userEvent.click(button("Discard"));
      const confirm = await screen.findByRole<HTMLButtonElement>("button", {
        name: "Discard changes",
      });
      await waitFor(() => expect(confirm.disabled).toBe(false));
      await userEvent.click(confirm);
      expect(screen.queryByRole("textbox", { name: "Profile name" })).toBeNull();
      expect(screen.queryByText("unsaved")).toBeNull();
      expect(await screen.findByRole("button", { name: /^Model for builder: / })).toBeTruthy();
    });

    it("focus the project table when a link points at agent profiles", async () => {
      const profiles = { builder: { provider: "claude", model: "opus" } };
      mountAgentProfiles(profiles, undefined, { search: "?project=default#profiles" });
      const title = await screen.findByRole("heading", { name: "Agent profiles" });
      await waitFor(() => expect(document.activeElement).toBe(title));
      expect(button(/^Model for builder: /)).toBeTruthy();
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    it("open on who takes over from the one the address names, with the person in it", async () => {
      const profiles = { builder: { provider: "claude", model: "opus" } };
      mountAgentProfiles(profiles, undefined, {
        search: "?project=default&takes_over_from=builder#profiles",
      });
      const list = await screen.findByRole("dialog", { name: "If builder can't run" });
      expect(list.contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{Escape}");
      expect(screen.queryByRole("dialog")).toBeNull();
      expect(document.activeElement).toBe(button(/^If builder can't run: /));
    });

    it("keep the person on the entry they move, though another one reads the same", async () => {
      const { call } = mountAgentProfiles({
        builder: {
          provider: "claude",
          model: "opus",
          fallback: ["codex", "codex/auto:default", "triage"],
        },
        triage: { provider: "claude", model: "haiku" },
      });
      await openAgentProfiles();
      await userEvent.click(button(/^If builder can't run: /));
      const [first] = screen.getAllByRole("button", { name: "Move Codex default down" });
      if (first) await userEvent.click(first);
      await userEvent.keyboard("{Enter}");
      await waitFor(() =>
        expect(call).toHaveBeenLastCalledWith(
          "config.edit",
          expect.objectContaining({
            edits: [
              {
                op: "set",
                path: ["agent_profiles", "builder", "fallback"],
                value: ["codex/auto:default", "triage", "codex"],
              },
            ],
          }),
        ),
      );
    });

    it.each<[string, string, "admin" | "runner"]>([
      ["the address names one that is not there", "spare", "admin"],
      ["the person may only read them", "builder", "runner"],
    ])("open on their table when %s", async (_when, profile, role) => {
      const profiles = { builder: { provider: "claude", model: "opus" } };
      mountAgentProfiles(profiles, undefined, {
        search: `?project=default&takes_over_from=${profile}#profiles`,
        role,
      });
      const title = await screen.findByRole("heading", { name: "Agent profiles" });
      await waitFor(() => expect(document.activeElement).toBe(title));
      expect(screen.queryByRole("dialog")).toBeNull();
    });

    it("are found by what their rule reads and by what it stands for today", async () => {
      mountAgentProfiles({
        builder: { provider: "claude", model: "opus" },
        reviewer: { provider: "codex", model: "gpt-6.2-sol" },
      });
      const search = await screen.findByLabelText("Search settings");
      fireEvent.change(search, { target: { value: "opus 5.6" } });
      expect(await screen.findByRole("button", { name: /^Model for builder: / })).toBeTruthy();
      expect(screen.queryByRole("button", { name: /^Model for reviewer: / })).toBeNull();
    });
  });
  it.each([
    ["Providers", "provider", "Launch with", "claude", { cli: "claude" }],
    ["Commands", "command", "Command", "cargo test", { cmd: "cargo test" }],
  ] as const)(
    "creates %s in the draft and waits for an explicit save",
    async (section, entry, field, value, expected) => {
      const { call } = mountFields(
        ({ source, edits }) => ({
          source: edits ? `${source}# staged` : source,
          fields: [BASE],
          values: edits ? { [section.toLowerCase()]: { checks: expected } } : {},
        }),
        "admin",
        "project",
        undefined,
        "?project=default",
      );
      await userEvent.click(
        await screen.findByRole("tab", { name: section === "Providers" ? "Agents" : section }),
      );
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
        project: "default",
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
  it("shows diagnostics as YAML changes and keeps the draft and original revision after a rejected save", async () => {
    const { call } = mountFields(({ source }) => ({ source, fields: [BASE], values: {} }));
    const respond = call.getMockImplementation();
    call.mockImplementation(async (method, params) => {
      if (method === "config.check")
        return {
          ok: false,
          diagnostics: [
            {
              rule: "yaml",
              message: "Missing closing bracket.",
              fix: "Add ].",
              line: 2,
              column: 4,
            },
          ],
        } as never;
      if (method === "config.save" && (params as { source: string }).source === "bad")
        throw new YuntaRpcError({
          code: "invalid",
          rule: "config_parse",
          problem: "Invalid configuration.",
          fix: "Use a mapping.",
        });
      return (await respond?.(method, params)) as never;
    });
    await screen.findByLabelText("Base branch");
    expect(screen.queryByRole("button", { name: "Validate" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    const yaml = () => screen.getByLabelText<HTMLTextAreaElement>("project configuration YAML");
    const save = screen.getByRole<HTMLButtonElement>("button", { name: "Save" });
    fireEvent.change(yaml(), { target: { value: "project:\n  [" } });
    expect((await screen.findByRole("alert")).textContent).toContain("Missing closing bracket.");
    expect(screen.getByRole("alert").textContent).toContain("Line 2, column 4");
    expect(screen.getByRole("alert").textContent).toContain("Add ].");
    expect(yaml().getAttribute("aria-invalid")).toBe("true");
    expect(save.disabled).toBe(true);
    expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());

    fireEvent.click(screen.getByRole("button", { name: "Fields" }));
    expect(save.disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    expect(yaml().value).toBe("project:\n  [");
    fireEvent.change(yaml(), { target: { value: "bad" } });
    fireEvent.click(save);
    expect((await screen.findByRole("alert")).textContent).toContain("Use a mapping.");
    expect(yaml().value).toBe("bad");
    expect(yaml().getAttribute("aria-invalid")).toBe("true");
    expect(save.disabled).toBe(true);
    fireEvent.change(yaml(), { target: { value: "project: {}" } });
    fireEvent.click(save);
    await screen.findByText("Configuration saved.");
    expect(call).toHaveBeenCalledWith("config.save", {
      scope: "project",
      project: "default",
      source: "project: {}",
      expected: { kind: "revision", sha256: "rev-a" },
    });
    expect(screen.queryByRole("alert")).toBeNull();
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
      if (method === "connector.project_sources") return EMPTY_SOURCES as never;
      if (method === "connector.delivery") return NO_DELIVERY as never;
      if (method === "settings.list") return { items: [PERSONAL] } as never;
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
      expect(callSpy).toHaveBeenCalledWith("project.init", { dry_run: false, project: "default" });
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
      if (method === "connector.project_sources") return EMPTY_SOURCES as never;
      if (method === "connector.delivery") return NO_DELIVERY as never;
      if (method === "settings.list") return { items: [PERSONAL] } as never;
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
              summary: "Remove prior starter pinned model from 1 profile",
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
      expect(screen.getByText("A project admin can apply this migration.")).toBeTruthy();
    });
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Initialize starter config" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Apply migration" })).toBeNull();
    expect(callSpy).not.toHaveBeenCalledWith("project.init", expect.anything());
  });

  it("shows advisory ConfigYaml migration diff and applies with CAS expected_revisions without false conflict on save", async () => {
    let projectConfig: ConfigSourceView = {
      scope: "project",
      source: "agent_profiles:\n  builder:\n    provider: claude\n    model: claude-sonnet-4-6\n",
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
      if (method === "connector.project_sources") return EMPTY_SOURCES as never;
      if (method === "connector.delivery") return NO_DELIVERY as never;
      if (method === "settings.list") return { items: [PERSONAL] } as never;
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
                  summary: "Remove prior starter pinned model from 1 profile",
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
          source: "agent_profiles:\n  builder:\n    provider: claude\n",
          revision: "sha-after-mig",
        };
        return {
          ok: true,
          maintenance_cleared: false,
          applied: [
            {
              id: "config.project.auto_models",
              domain: "config_yaml",
              detail: "removed pinned model from 1 profile",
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
      target: { value: "agent_profiles:\n  builder:\n    provider: claude\n# comment\n" },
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
      if (method === "connector.project_sources") return EMPTY_SOURCES as never;
      if (method === "connector.delivery") return NO_DELIVERY as never;
      if (method === "settings.list") return { items: [PERSONAL] } as never;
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
              summary: "Remove prior starter pinned model from 1 profile",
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
          problem: "Configuration changed on disk.",
          fix: "Reload migration plan and retry.",
          data: { found: "sha-fresh" },
        });
      }
      if (method === "config.get") {
        const p = params as { scope?: string };
        if (p.scope === "project") {
          return {
            scope: "project",
            source: "agent_profiles:\n  builder:\n    provider: claude\n",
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
      expect(screen.getByText("Configuration changed on disk.")).toBeTruthy();
      expect(screen.getByText("Reload migration plan and retry.")).toBeTruthy();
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
      if (method === "connector.project_sources") return EMPTY_SOURCES as never;
      if (method === "connector.delivery") return NO_DELIVERY as never;
      if (method === "settings.list") return { items: [PERSONAL] } as never;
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
            source: "agent_profiles:\n  builder:\n    provider: claude\n",
            revision: "rev-1",
          } as never;
        }
        return SAMPLE_EFFECTIVE_CONFIG as never;
      }
      if (method === "config.edit")
        return {
          source: (params as ConfigEditParams).source,
          fields: [BASE, BRANCH],
          values: {},
        } as never;
      if (method === "workspace.preview") {
        return {
          branch_name: "yunta/fragua/01arz3nd",
          worktree_rel_path: "acme-payments-api/01arz3nd",
        } as never;
      }
      if (method === "config.check") {
        throw new YuntaRpcError({
          code: "invalid",
          problem: "Unknown key `bogus` in config.yaml.",
        });
      }
      if (method === "adoption.promote") {
        return { ok: true } as never;
      }
      return {} as never;
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    renderSettings("project", queryClient);

    fireEvent.click(await screen.findByText("Effective settings and limits"));
    // Clicking Promote level opens 2-step confirmation modal instead of immediately calling RPC.
    fireEvent.click(screen.getByRole("button", { name: /promote level/i }));
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: /promote project adoption level/i })).toBeTruthy();
    });
    expect(callSpy).not.toHaveBeenCalledWith("adoption.promote", expect.anything());
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await userEvent.click(screen.getByRole("tab", { name: "Environment" }));
    // Fallback to workspace.preview resolves branch & worktree when loadDomainWasm rejects.
    await waitFor(() => {
      expect(screen.getByText("yunta/fragua/01arz3nd")).toBeTruthy();
      expect(screen.getByText("acme-payments-api/01arz3nd")).toBeTruthy();
    });

    fireEvent.click(screen.getByRole("button", { name: "Advanced YAML" }));
    fireEvent.change(screen.getByLabelText("project configuration YAML"), {
      target: { value: "bogus: true" },
    });
    await waitFor(() => {
      expect(screen.getByText("Unknown key `bogus` in config.yaml.")).toBeTruthy();
    });
  });
});

describe("Resolved settings controls", () => {
  it("shows the active approval rule once and saves a different choice", async () => {
    const approvals: ConfigField = {
      ...BASE,
      path: ["defaults", "ask"],
      label: "Approval requests",
      kind: "select",
      options: ["when_needed", "always"],
      rules: { inherited: "when_needed", origin: "Personal" },
      description: "When to ask for approval. Inherited from Personal.",
      effective: "when_needed",
    };
    const { call } = mountFields(({ source }) => ({ source, fields: [approvals], values: {} }));
    const mode = await screen.findByRole("combobox", { name: "Approval requests" });
    expect(
      within(mode)
        .getAllByRole("option")
        .map((option) => option.textContent),
    ).toEqual(["When needed", "Always ask"]);
    expect(screen.getByRole("option", { selected: true, name: "When needed" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Use default/ })).toBeNull();
    expect(screen.getAllByText(/Inherited from Personal/)).toHaveLength(1);
    expect(screen.getByText("Ask when a decision requires review.")).toBeTruthy();
    expect(screen.queryByText("Configuration keys")).toBeNull();
    fireEvent.change(mode, { target: { value: "always" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: [{ op: "set", path: approvals.path, value: "always" }] }),
      ),
    );
  });

  it("explains blocked and inherited choices and sends the numeric adoption level", async () => {
    const fields: ConfigField[] = [
      {
        ...BASE,
        path: ["defaults", "loads"],
        label: "Session settings",
        kind: "select",
        options: ["run", "person"],
        effective: "run",
        rules: {
          inherited: "run",
          origin: "Machine",
          blocked: { person: "Change this in Person." },
          impact: "Machine restricts this project to Run.",
        },
      },
      {
        ...BASE,
        path: ["metrics", "enabled"],
        label: "Collect metrics",
        kind: "toggle",
        effective: "false",
        rules: { inherited: "true" },
      },
      {
        ...BASE,
        path: ["adoption", "level"],
        label: "Adoption level",
        kind: "number",
        options: ["0", "1", "2", "3"],
        effective: "1",
        rules: { inherited: "1", blocked: { "3": "Organization limits adoption to Level 2." } },
      },
    ];
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${source}# level` : source,
      fields,
      values: { defaults: { loads: "person" }, metrics: { enabled: false } },
    }));
    const restricted = await screen.findByRole<HTMLInputElement>("radio", {
      name: "Personal settings",
    });
    expect(restricted.checked).toBe(false);
    expect(screen.getByRole<HTMLInputElement>("radio", { name: "Isolated" }).checked).toBe(true);
    expect(restricted.disabled).toBe(true);
    expect(screen.getByText("Change this in Person.")).toBeTruthy();
    expect(screen.getByText(/Requested Personal settings · Effective Isolated/)).toBeTruthy();
    const toggle = screen.getByRole<HTMLButtonElement>("switch", { name: "Collect metrics" });
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    expect(toggle.disabled).toBe(false);
    expect(screen.queryByRole("radio", { name: /Inherit/ })).toBeNull();
    expect(
      screen.getByRole<HTMLInputElement>("checkbox", { name: "Use default · Collect metrics" })
        .checked,
    ).toBe(false);
    expect(screen.getByRole<HTMLInputElement>("radio", { name: /^Level 3/ }).disabled).toBe(true);
    fireEvent.click(screen.getByRole("radio", { name: /^Level 2/ }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: ["adoption", "level"], value: 2 }],
        }),
      ),
    );
    fireEvent.click(screen.getByRole("checkbox", { name: "Use default · Collect metrics" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "unset", path: ["metrics", "enabled"] }],
        }),
      ),
    );
  });

  it.each([
    ["Machine", "Use machine setting"],
    ["Personal", "Use this computer’s setting"],
    ["Organization", "Use organization setting"],
  ])("names the %s source once on the checkbox", async (origin, name) => {
    mountFields(({ source }) => ({
      source,
      fields: [
        {
          ...BASE,
          path: ["metrics", "enabled"],
          label: "Collect metrics",
          description: "Record usage for Health.",
          kind: "toggle",
          effective: "true",
          rules: { inherited: "true", origin },
        },
      ],
      values: {},
    }));
    const follow = await screen.findByRole<HTMLInputElement>("checkbox", {
      name: `${name} · Collect metrics`,
    });
    expect(follow.checked).toBe(true);
    expect(screen.queryByText(/inherited from/i)).toBeNull();
    expect(
      screen.getByRole<HTMLButtonElement>("switch", { name: "Collect metrics" }).disabled,
    ).toBe(true);
  });

  it.each([true, false])(
    "displays %s while following, pins that value, flips and restores it with the keyboard",
    async (initial) => {
      const user = userEvent.setup();
      const path = ["metrics", "enabled"];
      const { call } = mountFields(({ source, edits }) => {
        const edit = edits?.[0];
        const local =
          edit?.op === "set"
            ? Boolean(edit.value)
            : edit || source === SOURCE
              ? undefined
              : source.includes("true");
        return {
          source: local === undefined ? SOURCE : `metrics: {enabled: ${String(local)}}`,
          fields: [
            {
              ...BASE,
              path,
              label: "Collect metrics",
              kind: "toggle",
              effective: String(local ?? initial),
              rules: { inherited: String(initial) },
            },
          ],
          values: local === undefined ? {} : { metrics: { enabled: local } },
        };
      });
      const toggle = await screen.findByRole<HTMLButtonElement>("switch", {
        name: "Collect metrics",
      });
      const follow = screen.getByRole<HTMLInputElement>("checkbox", {
        name: "Use default · Collect metrics",
      });
      expect(toggle.disabled).toBe(true);
      expect(toggle.getAttribute("aria-checked")).toBe(String(initial));
      expect(follow.checked).toBe(true);
      expect(
        call.mock.calls.filter(([name, p]) => name === "config.edit" && "edits" in p),
      ).toHaveLength(0);
      follow.focus();
      await user.keyboard(" ");
      expect(toggle.disabled).toBe(false);
      expect(toggle.getAttribute("aria-checked")).toBe(String(initial));
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith(
          "config.edit",
          expect.objectContaining({ edits: [{ op: "set", path, value: initial }] }),
        ),
      );
      toggle.focus();
      await user.keyboard(" ");
      await waitFor(() => expect(toggle.getAttribute("aria-checked")).toBe(String(!initial)));
      expect(screen.queryByText(/Requested (On|Off)/)).toBeNull();
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith(
          "config.edit",
          expect.objectContaining({ edits: [{ op: "set", path, value: !initial }] }),
        ),
      );
      await user.click(follow);
      await waitFor(() => expect(toggle.disabled).toBe(true));
      expect(toggle.getAttribute("aria-checked")).toBe(String(initial));
      await waitFor(() =>
        expect(call).toHaveBeenCalledWith(
          "config.edit",
          expect.objectContaining({ edits: [{ op: "unset", path }] }),
        ),
      );
      await waitFor(() => expect(screen.queryByText("unsaved")).toBeNull());
      expect(call).not.toHaveBeenCalledWith("config.save", expect.anything());
    },
  );
  it("keeps an organization restriction visible while permitting reset of an ineffective override", async () => {
    const { call } = mountFields(({ source }) => ({
      source,
      values: { side_chat: { enabled: true } },
      fields: [
        {
          ...BASE,
          kind: "toggle",
          label: "Answer questions",
          path: ["side_chat", "enabled"],
          effective: "false",
          rules: {
            inherited: "false",
            origin: "Organization",
            blocked: { true: "The organization disables side chat." },
            impact: "Disabled by the organization.",
          },
        },
      ],
    }));
    const toggle = await screen.findByRole<HTMLButtonElement>("switch", {
      name: "Answer questions",
    });
    expect(toggle.disabled).toBe(true);
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    expect(screen.getByText("Disabled by the organization.")).toBeTruthy();
    await userEvent.click(screen.getByRole("checkbox", { name: /Answer questions/ }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({ edits: [{ op: "unset", path: ["side_chat", "enabled"] }] }),
      ),
    );
  });
  it("does not invent a switch position when the parent cannot be read", async () => {
    mountFields(({ source }) => ({
      source,
      values: {},
      fields: [
        {
          ...BASE,
          kind: "toggle",
          label: "Collect metrics",
          path: ["metrics", "enabled"],
          effective: null,
        },
      ],
    }));
    await screen.findByText("Default unavailable");
    expect(screen.queryByRole("switch", { name: "Collect metrics" })).toBeNull();
    expect(screen.getByText(/Default unavailable/)).toBeTruthy();
  });

  it("offers command references, focuses new rows, and never submits blanks", async () => {
    const guards: ConfigField = {
      ...BASE,
      path: ["guards"],
      label: "Guards",
      kind: "list",
      effective: "check, lint",
    };
    const catalog = {
      commands: ["check", "lint", "test"],
      environments: [],
      providers: [],
      agent_profiles: [],
      secrets: [],
    };
    const { call } = mountFields(({ source, edits }) => ({
      fields: [guards, BASE],
      catalog,
      source: edits ? `${source}# list` : source,
      values: { guards: edits?.[0]?.op === "set" ? edits[0].value : ["check", "lint"] },
    }));
    fireEvent.click(await screen.findByRole("button", { name: "Add item to Guards" }));
    const row = screen.getByLabelText<HTMLInputElement>("Guards 3");
    expect(document.activeElement).toBe(row);
    expect(screen.getByRole("group", { name: "Guards" }).contains(row)).toBe(true);
    expect(row.getAttribute("aria-describedby")).toBeTruthy();
    expect(Array.from(row.list?.options ?? [], (option) => option.value)).toEqual([
      "check",
      "lint",
      "test",
    ]);
    expect(screen.queryByText("unsaved")).toBeNull();
    expect(screen.queryByText(/Checking changes/)).toBeNull();
    fireEvent.change(row, { target: { value: "ghost" } });
    expect(screen.getByText(/No matching command/)).toBeTruthy();
    fireEvent.change(row, { target: { value: "test" } });
    fireEvent.click(screen.getByRole("button", { name: "Move Guards 3 up" }));
    expect(document.activeElement).toBe(screen.getByLabelText("Guards 2"));
    expect(screen.getByLabelText<HTMLInputElement>("Guards 2").value).toBe("test");
    fireEvent.keyDown(document.activeElement ?? row, { key: "ArrowUp", altKey: true });
    expect(document.activeElement).toBe(screen.getByLabelText("Guards 1"));
    fireEvent.click(screen.getByRole("button", { name: "Remove Guards 3" }));
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: ["guards"], value: ["test", "check"] }],
        }),
      ),
    );
    fireEvent.change(screen.getByLabelText("Guards 1"), { target: { value: "" } });
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Save" }).disabled).toBe(true);
    expect(screen.getByText(/empty item/)).toBeTruthy();
    expect(call).not.toHaveBeenCalledWith(
      "config.edit",
      expect.objectContaining({
        edits: [expect.objectContaining({ value: expect.arrayContaining([""]) })],
      }),
    );
  });

  it("keeps requested environment names separate from an empty effective list", async () => {
    const field: ConfigField = {
      ...BASE,
      path: ["env", "pass"],
      section: "Environment",
      kind: "list",
      label: "Environment variables",
      effective: "",
      rules: { inherited: "ALLOWED", impact: "Change the allowed variables in Person." },
    };
    mountFields(({ source }) => ({
      source,
      fields: [field],
      values: { env: { pass: ["RESTRICTED"] } },
    }));
    const variable = await screen.findByLabelText<HTMLInputElement>("Environment variables 1");
    expect(
      within(screen.getByRole("region", { name: "Environment settings" }))
        .getByRole("link", { name: "This computer" })
        .getAttribute("href"),
    ).toBe("/settings/person#environment");
    expect(variable.value).toBe("RESTRICTED");
    expect(Array.from(variable.list?.options ?? [], (option) => option.value)).toEqual(["ALLOWED"]);
    expect(screen.getByText(/Effective None/)).toBeTruthy();
    expect(screen.getByText(/No environment variables pass through/)).toBeTruthy();
    expect(screen.getByText(/Change the allowed variables/)).toBeTruthy();
  });

  it("groups Limits, explains the limit that holds, and preserves compound durations", async () => {
    const fields: ConfigField[] = [
      VISITS,
      {
        ...VISITS,
        path: ["limits", "tokens_per_run"],
        label: "Tokens",
        row: "Each run",
        kind: "text",
        effective: null,
        rules: { quantity: "tokens" },
      },
      {
        ...VISITS,
        path: ["limits", "parallel_runs"],
        label: "Parallel runs",
        effective: "4",
        rules: { impact: "The Machine limit is 4." },
      },
      {
        ...VISITS,
        path: ["limits", "session_idle"],
        label: "Idle timeout",
        kind: "text",
        effective: "600s",
        rules: { quantity: "duration" },
      },
      {
        ...VISITS,
        path: ["limits", "disk"],
        label: "Disk space",
        kind: "text",
        effective: "16777216",
        rules: { quantity: "bytes" },
      },
    ];
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${source}# time` : source,
      fields,
      values: {
        limits: {
          parallel_runs: 8,
          disk: "16MiB",
          session_idle: edits?.[0]?.op === "set" ? edits[0].value : "10m",
        },
      },
    }));
    for (const name of ["Cost and tokens", "Concurrency", "Execution", "Timeouts", "Storage"])
      expect(await screen.findByRole("heading", { name })).toBeTruthy();
    expect(screen.getByText(/Requested 8 · Effective 4/)).toBeTruthy();
    expect(screen.getByText("The Machine limit is 4.")).toBeTruthy();
    expect(screen.queryByText(/Effective (600s|16777216)/)).toBeNull();
    const duration = screen.getByLabelText<HTMLInputElement>("Idle timeout");
    expect(duration.value).toBe("10");
    expect(screen.getByLabelText<HTMLSelectElement>("Idle timeout unit").value).toBe("m");
    expect(screen.getByLabelText<HTMLSelectElement>("Disk space unit").value).toBe("MiB");
    fireEvent.click(screen.getByRole("button", { name: "Advanced value for Idle timeout" }));
    expect(duration.value).toBe("10m");
    expect(screen.queryByText("unsaved")).toBeNull();
    fireEvent.change(duration, { target: { value: "1h 30m" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: ["limits", "session_idle"], value: "1h 30m" }],
        }),
      ),
    );
    fireEvent.change(screen.getByLabelText("Search settings"), { target: { value: "each run" } });
    expect(screen.queryByLabelText("Idle timeout")).toBeNull();
    expect(screen.getByLabelText("Each run: Tokens")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Clear search" }));
    expect(screen.getByLabelText<HTMLInputElement>("Idle timeout").value).toBe("1h 30m");
  });

  const limitOf = (row: string, path: [string, string, string], effective: (string | null)[]) => {
    const [mapping, ...keys] = path;
    const about = "What it may use. Empty is no limit.";
    return ["Cost", "Tokens"].map((label, at): ConfigField => {
      const quantity = at === 0 ? ("money" as const) : ("tokens" as const);
      return {
        label,
        row,
        path: [mapping, keys[at] ?? ""],
        section: "Limits",
        kind: "text",
        description: about,
        options: [],
        effective: effective[at] ?? null,
        rules: { quantity },
      };
    });
  };

  it("shows a limit as one line in dollars and in tokens, and takes an empty field as none", async () => {
    const fields = [
      ...limitOf("Each run", ["limits", "cost_per_run", "tokens_per_run"], ["$25", null]),
      ...limitOf("Side chat, each day", ["side_chat", "cost_per_day", "tokens_per_day"], []),
    ];
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${source}# limit` : source,
      fields,
      values: { limits: { cost_per_run: 25 } },
    }));
    const cost = await screen.findByLabelText<HTMLInputElement>("Each run: Cost");
    const tokens = screen.getByLabelText<HTMLInputElement>("Each run: Tokens");
    expect([cost.value, tokens.value, tokens.placeholder]).toEqual(["25", "", "No limit"]);
    expect(screen.getAllByText("What it may use. Empty is no limit.")).toHaveLength(2);
    expect(screen.getByText("1 of 2 set here")).toBeTruthy();

    fireEvent.change(tokens, { target: { value: "$5" } });
    expect(tokens.getAttribute("aria-invalid")).toBe("true");
    expect(screen.getByText("Write tokens, such as 40M or 600,000.")).toBeTruthy();
    const sent = (edits: unknown) =>
      waitFor(() =>
        expect(call).toHaveBeenLastCalledWith("config.edit", expect.objectContaining({ edits })),
      );
    fireEvent.change(tokens, { target: { value: "40M" } });
    await sent([{ op: "set", path: ["limits", "tokens_per_run"], value: "40M" }]);
    fireEvent.change(cost, { target: { value: "30" } });
    await sent([{ op: "set", path: ["limits", "cost_per_run"], value: "$30" }]);
    fireEvent.change(cost, { target: { value: "" } });
    await sent([{ op: "unset", path: ["limits", "cost_per_run"] }]);
  });

  it("draws the limit of a session and what is kept inside the limit of the run", async () => {
    const run = (effective: (string | null)[]) => [
      ...limitOf("Each run", ["limits", "cost_per_run", "tokens_per_run"], effective),
      ...limitOf(
        "Each session of an agent",
        ["limits", "cost_per_session", "tokens_per_session"],
        ["$5", "8M"],
      ),
      ...limitOf(
        "Kept for after the plan",
        ["limits", "downstream_cost", "downstream_tokens"],
        ["$4"],
      ),
    ];
    const drawn = async (effective: (string | null)[]) => {
      mountFields(({ source }) => ({ source, fields: run(effective), values: {} }));
      await screen.findByLabelText("Each run: Cost");
      const bars = screen.queryAllByRole("img").map((bar) => bar.getAttribute("aria-label"));
      cleanup();
      return bars;
    };
    expect(await drawn(["$25", "40M"])).toEqual([
      "$5 of the run's $25",
      "$4 kept of the run's $25",
    ]);
    expect(await drawn([null, "40M"])).toEqual(["8M of the run's 40M"]);
    expect(await drawn([])).toEqual([]);
  });

  it("says what a layer above does to each amount of a line", async () => {
    const [cost, tokens] = limitOf(
      "Kept for after the plan",
      ["limits", "downstream_cost", "downstream_tokens"],
      ["$4", "6M"],
    );
    if (!cost || !tokens) throw new Error("a line has two fields");
    const impact = "Organization keeps $4. This layer can keep more, not less.";
    mountFields(({ source }) => ({
      source,
      fields: [
        { ...cost, rules: { quantity: "money", impact } },
        { ...tokens, description: `${tokens.description} Inherited from Machine.` },
      ],
      values: { limits: { downstream_cost: "$1" } },
    }));
    const field = await screen.findByLabelText<HTMLInputElement>("Kept for after the plan: Tokens");
    expect(field.placeholder).toBe("6M");
    const says = document.getElementById(field.getAttribute("aria-describedby") ?? "");
    expect([...(says?.children ?? [])].map((line) => line.textContent?.trim())).toEqual([
      "What it may use. Empty is no limit.",
      `Cost: $4 holds. ${impact}`,
      "Tokens: Inherited from Machine.",
    ]);
  });

  it("shows the prices a person set of a model as one line, and removes them together", async () => {
    const rate = { input: "$1", cache_read: "$0.10", output: "$4" };
    const fields = Object.entries({ input: "Input", cache_read: "Cache read", output: "Output" });
    const { call } = mountFields(
      ({ source, edits }) => ({
        source: edits ? `${source}# price` : source,
        fields: fields.map(
          ([key, label]): ConfigField => ({
            label,
            row: "internal-coder-2",
            path: ["prices", "models", "internal-coder-2", key],
            section: "Prices",
            kind: "text",
            description: "Dollars for a million tokens.",
            options: [],
            effective: rate[key as keyof typeof rate],
            rules: { quantity: "money" },
          }),
        ),
        values: { prices: { models: { "internal-coder-2": rate } } },
      }),
      "admin",
      "person",
      undefined,
      "#providers",
    );
    await screen.findByLabelText("internal-coder-2: Cache read");
    const read = screen.getByLabelText<HTMLInputElement>("internal-coder-2: Cache read");
    expect(read.value).toBe("0.10");
    fireEvent.change(read, { target: { value: "0" } });
    expect(read.getAttribute("aria-invalid")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Remove your price of internal-coder-2" }));
    await waitFor(() =>
      expect(call).toHaveBeenLastCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "unset", path: ["prices", "models", "internal-coder-2"] }],
        }),
      ),
    );
  });

  it.each(["project", "person"] as const)(
    "finds visible values in %s without indexing command bodies or credentials",
    async (scope) => {
      mountFields(
        ({ source }) => ({
          source,
          fields: [BASE],
          values: {
            commands: {
              test: { cmd: "echo unlisted", secrets: ["PRIVATE_KEY"], environment: "ci" },
            },
            agent_profiles: { builder: { provider: "claude", model: "sonnet" } },
            providers: { internal: { env: { key: "unlisted-secret" } } },
          },
        }),
        "admin",
        scope,
      );
      const search = await screen.findByLabelText("Search settings");
      const terms =
        scope === "person"
          ? [
              ["Reasoning effort", "Agent profiles"],
              ["sonnet", "Agent profiles"],
              ["ACP executable", "Providers"],
            ]
          : [
              ["Secret names", "Commands"],
              ["Environment", "Commands"],
            ];
      for (const [term, group] of terms) {
        fireEvent.change(search, { target: { value: term } });
        expect(screen.getByRole("region", { name: `${group} settings` })).toBeTruthy();
      }
      for (const term of ["unlisted", "PRIVATE_KEY"]) {
        fireEvent.change(search, { target: { value: term } });
        expect(screen.getByText("No matching settings")).toBeTruthy();
      }
    },
  );
});

describe("Settings access and recovery", () => {
  it("keeps policy read-only for a runner while browser preferences apply immediately", async () => {
    const { call } = mountFields(
      ({ source }) => ({ source, values: {}, fields: [] }),
      "runner",
      "policy",
    );
    const field = await screen.findByLabelText<HTMLInputElement>("Each day: Cost");
    expect(field.matches(":disabled")).toBe(true);
    expect(screen.getByRole("radio", { name: /Level 2/ }).matches(":disabled")).toBe(true);
    await userEvent.click(screen.getByText("Connector policy"));
    expect(screen.getByLabelText("Reconnect after (days)").matches(":disabled")).toBe(true);
    expect(
      screen.getByRole("switch", { name: /approval from another person/ }).matches(":disabled"),
    ).toBe(true);
    const stores = within(screen.getByRole("group", { name: "Allowed credential stores" }));
    expect(stores.getByRole("radio", { name: "Selected" }).matches(":disabled")).toBe(true);
    expect(screen.queryByRole("button", { name: /Save signed policy/ })).toBeNull();
    await userEvent.click(screen.getByRole("link", { name: "Appearance" }));
    const motion = await screen.findByRole("switch", { name: "Reduce motion" });
    const previous = motion.getAttribute("aria-checked");
    fireEvent.click(motion);
    expect(motion.getAttribute("aria-checked")).not.toBe(previous);
    expect(document.documentElement.dataset.reducedMotion).toBe(
      motion.getAttribute("aria-checked"),
    );
    fireEvent.click(motion);
    expect(call).not.toHaveBeenCalledWith("policy.save", expect.anything());
  });

  it("preserves an invalid cell while another value in the same array changes", async () => {
    const { call } = mountFields(({ source, edits }) => ({
      source: edits ? `${source}# item` : source,
      fields: [BASE],
      values: { future: edits?.[0]?.op === "set" ? edits[0].value : [3, 4] },
    }));
    fireEvent.click(await screen.findByRole("button", { name: "Other settings" }));
    fireEvent.click(screen.getByText("future · 2"));
    fireEvent.change(screen.getByLabelText("Item 1"), { target: { value: "-" } });
    fireEvent.change(screen.getByLabelText("Item 2"), { target: { value: "5" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: ["future"], value: [3, 5] }],
        }),
      ),
    );
    expect(screen.getByLabelText<HTMLInputElement>("Item 1").value).toBe("-");
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Save" }).disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("Item 1"), { target: { value: "7" } });
    await waitFor(() =>
      expect(screen.getByRole<HTMLButtonElement>("button", { name: "Save" }).disabled).toBe(false),
    );
    expect(call).toHaveBeenCalledWith(
      "config.edit",
      expect.objectContaining({
        edits: [{ op: "set", path: ["future"], value: [7, 5] }],
      }),
    );
  });

  it("gives the source of the polling interval once and explains zero", async () => {
    const poll: ConfigField = {
      ...BASE,
      section: "Delivery",
      label: "Polling interval",
      path: ["forge", "poll"],
      description: "How often Yunta checks for pull request updates. Inherited from Personal.",
      rules: {
        quantity: "duration",
        origin: "Personal",
        inherited: "0s",
        zero: "Zero turns off periodic checks.",
      },
      effective: "0s",
    };
    mountFields(({ source }) => ({ source, fields: [poll], values: {} }), "admin", "delivery");
    const input = await screen.findByLabelText<HTMLInputElement>("Polling interval");
    expect(input.placeholder).toBe("0");
    expect(screen.getAllByText(/Inherited from Personal/)).toHaveLength(1);
    expect(screen.getByText("Zero turns off periodic checks.")).toBeTruthy();
  });

  it("names merge actions and writes the selected configuration key", async () => {
    const merge: ConfigField = {
      ...BASE,
      label: "Merge method",
      kind: "select",
      section: "Delivery",
      path: ["merge_queue", "mode"],
      options: ["pr_api_strict", "external", "manual_pr_merge"],
      effective: "pr_api_strict",
    };
    const stale: ConfigField = {
      ...merge,
      label: "Stale approvals",
      path: ["merge_queue", "on_stale_approval"],
      options: ["sync_before_approval", "require_reapproval"],
      effective: "sync_before_approval",
    };
    const { call } = mountFields(({ source }) => ({ source, fields: [merge, stale], values: {} }));
    fireEvent.change(await screen.findByLabelText("Search settings"), {
      target: { value: "merge method" },
    });
    fireEvent.change(screen.getByLabelText("Search settings"), { target: { value: "" } });
    const method = await screen.findByRole("combobox", { name: "Merge method" });
    expect(screen.getByRole("option", { name: "Yunta merges", selected: true })).toBeTruthy();
    expect(screen.getByText(/Yunta syncs and verifies the branch/)).toBeTruthy();
    expect(screen.getByText(/Update the branch against the base/)).toBeTruthy();
    expect(screen.queryByText("pr_api_strict")).toBeNull();
    fireEvent.change(method, { target: { value: "manual_pr_merge" } });
    await waitFor(() =>
      expect(call).toHaveBeenCalledWith(
        "config.edit",
        expect.objectContaining({
          edits: [{ op: "set", path: merge.path, value: "manual_pr_merge" }],
        }),
      ),
    );
  });
});

it("keeps a blank new row out of edits to existing list items", async () => {
  const warm: ConfigField = {
    ...BASE,
    path: ["workspace", "warm"],
    label: "Warm directories",
    kind: "list",
    effective: "target",
  };
  const { call } = mountFields(({ source, edits }) => ({
    source,
    fields: [warm],
    values: { workspace: { warm: edits?.[0]?.op === "set" ? edits[0].value : ["target"] } },
  }));
  fireEvent.click(await screen.findByRole("button", { name: "Add item to Warm directories" }));
  fireEvent.change(screen.getByLabelText("Warm directories 1"), { target: { value: "cache" } });
  expect(screen.queryByLabelText("Warm directories 3")).toBeNull();
  await waitFor(() =>
    expect(call).toHaveBeenCalledWith(
      "config.edit",
      expect.objectContaining({
        edits: [{ op: "set", path: warm.path, value: ["cache"] }],
      }),
    ),
  );
});

it("restores the saved unit with its amount when undoing an invalid change", async () => {
  const timeout: ConfigField = {
    ...BASE,
    label: "Idle timeout",
    path: ["limits", "session_idle"],
    rules: { quantity: "duration" },
    effective: "600s",
  };
  mountFields(({ source }) => ({
    source,
    fields: [timeout],
    values: { limits: { session_idle: "10m" } },
  }));
  const unit = await screen.findByLabelText<HTMLSelectElement>("Idle timeout unit");
  fireEvent.change(unit, { target: { value: "h" } });
  fireEvent.change(screen.getByLabelText("Idle timeout"), { target: { value: "-" } });
  fireEvent.click(screen.getByRole("button", { name: "Undo pending edits" }));
  expect(unit.value).toBe("m");
  expect(screen.getByLabelText<HTMLInputElement>("Idle timeout").value).toBe("10");
});

it("lets users inspect a compound duration as seconds without rewriting it", async () => {
  const timeout: ConfigField = {
    ...BASE,
    label: "Session timeout",
    path: ["limits", "session_wall"],
    rules: { quantity: "duration" },
    effective: "5400s",
  };
  mountFields(({ source }) => ({
    source,
    fields: [timeout],
    values: { limits: { session_wall: "1h 30m" } },
  }));
  fireEvent.click(
    await screen.findByRole("button", { name: "Use amount and unit for Session timeout" }),
  );
  expect(screen.getByLabelText<HTMLInputElement>("Session timeout").value).toBe("5400");
  expect(screen.getByLabelText<HTMLSelectElement>("Session timeout unit").value).toBe("s");
  fireEvent.click(screen.getByRole("button", { name: "Advanced value for Session timeout" }));
  expect(screen.getByLabelText<HTMLInputElement>("Session timeout").value).toBe("1h 30m");
  expect(screen.queryByText("unsaved")).toBeNull();
});

describe("What a step does outside its plan", () => {
  const TITLE = "When a step needs something outside the plan";
  const NEEDS = "Name a place or a number of files.";
  type User = ReturnType<typeof userEvent.setup>;
  const describedBy = (field: HTMLElement) =>
    document.getElementById(field.getAttribute("aria-describedby") ?? "") as HTMLElement;

  /** The settings of a person who says `own` under an organization that says `above`. */
  async function mountLayer(own?: OutsidePlan, above?: OutsidePlan) {
    const saidIn = (source: string): OutsidePlan | undefined => {
      const said = /^permissions: (.*)$/m.exec(source)?.[1];
      return source === SOURCE ? own : said && JSON.parse(said).outside_plan;
    };
    const { call } = mountFields(
      ({ source, edits }) => {
        let said = saidIn(source);
        for (const edit of edits ?? []) {
          expect(edit.path).toEqual(OUTSIDE_PLAN_PATH);
          said = edit.op === "set" ? asWritten(edit.value as OutsidePlan) : undefined;
        }
        const permissions = said && { outside_plan: said };
        return {
          source: edits?.length
            ? `version: 1\n${permissions ? `permissions: ${JSON.stringify(permissions)}\n` : ""}`
            : source,
          fields: [fieldSaying(said, above)],
          values: permissions ? { permissions } : {},
        };
      },
      "admin",
      "person",
    );
    await screen.findByRole("radiogroup", { name: TITLE }, { timeout: 10_000 });
    /** What the page asked the daemon to write, oldest first. `undefined` takes the value out. */
    const written = () =>
      call.mock.calls
        .filter(([method]) => method === "config.edit")
        .flatMap(([, params]) => (params as ConfigEditParams).edits ?? [])
        .map((edit) => (edit.op === "set" ? edit.value : undefined));
    return {
      call,
      written,
      user: userEvent.setup({ delay: null }),
      save: () => screen.getByRole<HTMLButtonElement>("button", { name: "Save" }),
    };
  }
  const way = (name: string) => screen.getByRole<HTMLInputElement>("radio", { name });
  const place = (at: number) =>
    screen.getByRole<HTMLInputElement>("textbox", { name: `In these places ${at}` });
  const except = (at: number) =>
    screen.getByRole<HTMLInputElement>("textbox", { name: `Except in these places ${at}` });
  const files = () =>
    screen.getByRole<HTMLInputElement>("textbox", { name: "Or past files in one step" });
  const press = (user: User, name: string) => user.click(screen.getByRole("button", { name }));
  const picks = (name: string) => (user: User) => user.click(way(name));
  /** Every line and the count, as they are on screen. */
  const cases = () => screen.queryAllByRole<HTMLInputElement>("textbox", { name: /place|past/ });

  it.each<[string, OutsidePlan, (user: User) => Promise<void>, OutsidePlan, string, string[]]>([
    ["goes on", "never", picks("Go on and say so"), "go_on", "Go on and say so", []],
    ["always asks", "never", picks("Always ask first"), "ask", "Always ask first", []],
    ["stays inside", "ask", picks("Stay inside the plan"), "never", "Stay inside the plan", []],
    [
      "asks in some places and past some files",
      "ask",
      async (user) => {
        await picks("Ask first in some cases")(user);
        await user.type(place(1), "migrations/**");
        await press(user, "Add a place");
        await user.type(place(2), " src/billing/** ");
        await user.type(files(), "4x");
      },
      { ask_in: ["migrations/**", "src/billing/**"], ask_after_files: 4 },
      "Ask first in some cases",
      ["migrations/**", "src/billing/**", "4"],
    ],
    [
      "asks past some files alone",
      { ask_in: ["migrations/**"], ask_after_files: 4 },
      (user) => press(user, "Remove migrations/**"),
      { ask_after_files: 4 },
      "Ask first in some cases",
      ["", "4"],
    ],
    [
      "always asks but in some places",
      "ask",
      async (user) => {
        await press(user, "Except in some places");
        await user.type(except(1), "docs/**");
      },
      { go_on_in: ["docs/**"] },
      "Always ask first",
      ["docs/**"],
    ],
    [
      "always asks once no place is left out",
      { go_on_in: ["docs/**"] },
      (user) => press(user, "Remove docs/**"),
      "ask",
      "Always ask first",
      [],
    ],
  ])("writes that it %s, and reads it back", async (_, own, does, value, name, lines) => {
    const { user, save, call } = await mountLayer(own);
    await does(user);
    await waitFor(() => expect(save().disabled).toBe(false));
    await user.click(save());
    await waitFor(() => expect(call.mock.calls.some(([m]) => m === "config.save")).toBe(true));
    const saved = call.mock.calls.find(([method]) => method === "config.save")?.[1];
    expect((saved as { source: string }).source).toContain(
      `permissions: ${JSON.stringify({ outside_plan: value })}\n`,
    );
    cleanup();
    await mountLayer(value);
    expect(way(name).checked).toBe(true);
    expect(cases().map((line) => line.value)).toEqual(lines);
  });

  it("names the group, each option and what it says", async () => {
    await mountLayer();
    const group = within(screen.getByRole("radiogroup", { name: TITLE }));
    const OPTIONS = [
      ["Go on and say so", "You see it on the step, and again before it ships."],
      ["Ask first in some cases", "It goes on in the rest."],
      ["Always ask first", "The step waits. Steps that don’t depend on it go on."],
      ["Stay inside the plan", "The step does without it and says so."],
    ] as const;
    expect(group.getAllByRole("radio")).toEqual(OPTIONS.map(([name]) => way(name)));
    for (const [name, says] of OPTIONS) expect(describedBy(way(name)).textContent).toContain(says);
    expect(describedBy(way("Go on and say so")).textContent).toMatch(/^Default/);
    expect(way("Go on and say so").checked).toBe(true);
    expect(screen.getByText("For the runs you start.")).toBeTruthy();
    expect(screen.getByText(/a person decides anything that can’t be undone/)).toBeTruthy();
    expect(screen.getByText("Not set here")).toBeTruthy();
    expect(screen.queryByRole("button", { name: `Reset ${TITLE}` })).toBeNull();
  });

  it("keeps what a stricter layer rules out in reach, with its reason, and picks none of it", async () => {
    const { user, written } = await mountLayer(undefined, "ask");
    const why = "Your organization picked “Always ask first”. Here you can only be stricter.";
    expect(screen.getByText("From your organization")).toBeTruthy();
    expect(way("Always ask first").checked).toBe(true);
    for (const name of ["Go on and say so", "Ask first in some cases"]) {
      expect(way(name).getAttribute("aria-disabled")).toBe("true");
      expect(way(name).disabled, "whoever cannot see it grey gets to it").toBe(false);
      await user.click(way(name));
      expect(document.activeElement).toBe(way(name));
      expect(within(describedBy(way(name))).getByText(why)).toBeTruthy();
      expect(way(name).checked).toBe(false);
    }
    expect(way("Always ask first").checked).toBe(true);
    expect(cases(), "the places of a layer above are not of this one").toEqual([]);
    await user.click(way("Stay inside the plan"));
    await waitFor(() => expect(written()).toEqual(["never"]));
  });

  it("shows policy restrictions on this computer without targeting the active checkout", async () => {
    const stricter = "The policy sets a stricter limit.";
    window.localStorage.setItem("yunta.web.activeProject", "payments-api");
    const { call } = mountFields(
      ({ source }) => ({
        source,
        fields: [{ ...fieldSaying("go_on"), leeway: { ...layerSaying("go_on"), note: stricter } }],
        values: { permissions: { outside_plan: "go_on" } },
      }),
      "admin",
      "person",
    );
    expect(await screen.findByText(stricter)).toBeTruthy();
    expect(call).toHaveBeenCalledWith("config.edit", { scope: "person", source: SOURCE });
  });
  it("does not save a list with nothing in it, and says at the field what it lacks", async () => {
    const { user, written, save } = await mountLayer("ask");
    await user.click(way("Ask first in some cases"));
    expect(way("Ask first in some cases").checked).toBe(true);
    for (const field of [place(1), files()]) {
      expect(field.getAttribute("aria-invalid")).toBe("true");
      expect(describedBy(field).textContent).toBe(NEEDS);
    }
    await user.type(place(1), "  ");
    expect(save().disabled).toBe(true);
    await user.type(files(), "4");
    expect(screen.queryByText(NEEDS)).toBeNull();
    await waitFor(() => expect(written()).toEqual([{ ask_after_files: 4 }]));
    await waitFor(() => expect(save().disabled).toBe(false));
    await user.clear(files());
    expect(describedBy(files()).textContent).toBe(NEEDS);
    expect(save().disabled).toBe(true);
  });

  it("goes back to what the others say", async () => {
    const { user, written } = await mountLayer({ ask_in: ["migrations/**"] });
    expect(screen.getByText("Set here")).toBeTruthy();
    await press(user, `Reset ${TITLE}`);
    await waitFor(() => expect(written()).toEqual([undefined]));
    expect(await screen.findByText("Not set here")).toBeTruthy();
    expect(way("Go on and say so").checked).toBe(true);
    expect(cases()).toEqual([]);
  });

  it("goes through every option and every place with the keyboard, and keeps the places", async () => {
    const { user, save, written } = await mountLayer({
      ask_in: ["migrations/**"],
      ask_after_files: 4,
    });
    way("Ask first in some cases").focus();
    await user.tab();
    expect(document.activeElement).toBe(place(1));
    await user.tab();
    expect(document.activeElement).toBe(
      screen.getByRole("button", { name: "Remove migrations/**" }),
    );
    await user.tab();
    await user.keyboard("{Enter}");
    expect(document.activeElement, "the line it adds").toBe(place(2));
    await user.keyboard("docs/**");
    await user.tab();
    await user.keyboard("{Enter}");
    expect(document.activeElement, "the line that is left").toBe(place(1));
    await user.tab();
    await user.tab();
    await user.tab();
    expect(document.activeElement).toBe(files());

    way("Ask first in some cases").focus();
    for (const name of ["Always ask first", "Stay inside the plan", "Go on and say so"]) {
      await user.keyboard("{ArrowDown}");
      expect(document.activeElement).toBe(way(name));
      expect(way(name).checked).toBe(true);
    }
    await waitFor(() => expect(written().at(-1), "the last one it stood on").toBe("go_on"));
    await waitFor(() => expect(save().disabled, "the daemon answered").toBe(false));
    await user.keyboard("{ArrowDown}");
    expect(cases().map((line) => line.value)).toEqual(["migrations/**", "4"]);
  });
});
