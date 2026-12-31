// @vitest-environment jsdom
// What the New run screen owes a person beyond its script: who may start and where, a run that
// follows another, whose draft is whose, a start that ends after they left, the ways out and back,
// the setup of a project, the pickers under a hand and under a keyboard, and the limit of a run.
//
// Reached by: `web/src/protocol/queries.tsx`, `web/src/features/work/SetupReturn.tsx`, `web/src/components/AppShell.tsx`, `web/src/components/ProjectPicker.tsx`.

import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { onScreenOf, settle } from "../../lib/onScreen";
import { YuntaRpcError } from "../../protocol/client";
import type { InitializeResult, PreflightIssue, RunView } from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { ADMIN, DaemonStub, renderApp } from "./newRunApp";
import {
  refusalOf,
  reportOf,
  SCRIPT,
  scriptSummaries,
  scriptUsage,
  type Verdict,
} from "./newRunScript";

const RUNNER: InitializeResult = { ...ADMIN, role: "runner" };
const PROJECT = SCRIPT.project.name;
const projects = () => ({
  items: [`${PROJECT}=/code/payments-api`, "default=/code/payments-api", "shop=/code/shop"],
});
const STARTED = { id: "01JSTARTED0000000000000001", revision: 1 };
const STOPPED = {
  ...SCRIPT.recent_runs[0],
  id: "01JSTOPPED0000000000000001",
  workflow: "tidy",
  status: "stopped",
  request: "Round refunds",
  base_sha: "0000000",
  project: PROJECT,
} as RunView;

const NOT_INITIALIZED: PreflightIssue = {
  kind: { code: "project_not_initialized" },
  message: "repository is not initialized",
  fix: "run `yunta init`",
  remediation: { kind: "init_project" },
};
const NO_CLAUDE: PreflightIssue = {
  kind: {
    code: "provider",
    provider: "claude",
    issue: "provider_binary_not_found",
    binary: "claude",
  },
  message: "`claude` is not on `PATH`",
  fix: "install the CLI",
  remediation: { kind: "check_providers" },
};
/** What a person settles on another page. */
const NO_AGENT_PROFILE: PreflightIssue = {
  kind: { code: "missing_agent_profiles", agent_profiles: ["reviewer"] },
  message: "agent profile `reviewer` is not configured",
  fix: "add it to `agent_profiles`",
  remediation: { kind: "edit_execution", scope: "project" },
};

const user = userEvent.setup({ delay: null });

type Options = {
  answers?: ConstructorParameters<typeof DaemonStub>[0];
  person?: InitializeResult;
};

/** Opens the app at `at` and answers the first check with `verdict`, or leaves it open on `null`. */
async function open(at: string, { answers, person }: Options = {}, verdict: Verdict | null = {}) {
  const daemon = new DaemonStub(answers, person);
  const app = renderApp(at);
  await settle();
  if (verdict && daemon.sent.length > 0) await check(daemon, verdict);
  return { daemon, ...app };
}

/** Answers the last check with `verdict`. */
async function check(daemon: DaemonStub, verdict: Verdict = {}) {
  const last = daemon.sentTo("run.preflight").at(-1);
  if (!last) throw new Error("no check to answer");
  last.resolve(reportOf(last.params, "readiness", verdict));
  await settle();
}

async function press(name: string | RegExp) {
  await user.click(screen.getByRole("button", { name }));
  await settle();
}

async function follow(name: string) {
  await user.click(screen.getByRole("link", { name }));
  await settle();
}

const request = () => screen.getByRole<HTMLTextAreaElement>("textbox", { name: "Request" });

async function write(text: string) {
  await user.click(request());
  await user.clear(request());
  await user.type(request(), text);
}

const title = () => screen.getByRole("heading", { level: 1 }).textContent;
const words = () => screen.getAllByRole("alert").map((alert) => alert.textContent);
const starts = (daemon: DaemonStub) => daemon.sentTo("run.start").map(({ params }) => params);

/** Presses `name` on a correction, which starts once the daemon says from which commit. */
async function correct(daemon: DaemonStub, name = "Start run") {
  const sent = starts(daemon).length;
  await press(name);
  expect(starts(daemon)).toHaveLength(sent);
  await check(daemon);
}

beforeEach(() => {
  window.localStorage.clear();
  onScreenOf(1440);
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("who may start", () => {
  it("says what a person who only reads is missing, and sends nothing for them", async () => {
    const { daemon } = await open("/new", { person: { ...ADMIN, role: "viewer" } });
    const refusal = "Read-only session; runner role required to start a run.";
    expect(words().join()).toContain(refusal);
    await press("Start run");
    expect(document.activeElement?.textContent).toContain(refusal);
    expect(daemon.sent).toEqual([]);
  });

  it("asks for nothing in a workspace the person does not reach", async () => {
    window.localStorage.setItem(
      "yunta.web.workspaceProject",
      JSON.stringify({ activeWorkspace: "shop", activeProject: PROJECT }),
    );
    const workflows = vi.fn();
    const { daemon } = await open("/new", {
      answers: { "workspace.list": () => ({ items: [] }), "workflow.list": workflows },
    });
    expect(words().join()).toContain(
      "Run access is unavailable for the selected workspace and project.",
    );
    expect(workflows).not.toHaveBeenCalled();
    expect(daemon.sent).toEqual([]);
  });

  it("opens the picker without a project and only reads an authorized selection", async () => {
    const items: string[] = [];
    const project = vi.fn(({ name }) => ({ ...SCRIPT.project, name }));
    const workflows = vi.fn(() => ({ items: scriptSummaries() }));
    const { daemon } = await open("/new?workflow=tidy", {
      answers: {
        "project.list": () => ({ items: [...items] }),
        "project.get": project,
        "workflow.list": workflows,
      },
    });
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(project).not.toHaveBeenCalled();
    expect(workflows).not.toHaveBeenCalled();
    expect(daemon.sent).toEqual([]);
    const heading = within(screen.getByRole("heading", { level: 1 }));
    await user.click(heading.getByRole("button", { name: "Choose project" }));
    expect(await screen.findByText(/No projects are available/)).toBeTruthy();
    items.push("shop=/code/shop");
    await press("Refresh");
    await press(/^Open shop /);
    expect(project).toHaveBeenCalledWith({ name: "shop" });
    expect(workflows).toHaveBeenCalledWith({ project: "shop" });
    expect(daemon.sentTo("run.preflight").at(-1)?.params).toMatchObject({
      project: "shop",
      workflow: "acme/build",
    });
  });

  it("keeps workspace permissions, branches and preflight replies with their drafts", async () => {
    const items = [
      { id: "review", name: "Review", projects: [PROJECT], project_access: { [PROJECT]: "read" } },
      {
        id: "team",
        name: "Team",
        projects: [PROJECT, "hidden"],
        project_access: { [PROJECT]: "run" },
      },
    ];
    const { daemon } = await open("/new?workflow=tidy", {
      answers: { "workspace.list": () => ({ items }) },
    });
    await press("main");
    await user.click(screen.getByRole("radio", { name: /^release\/2.4/ }));
    await write("Standalone request");
    const switchTo = async (row: RegExp) => {
      await press(PROJECT);
      await user.click(await screen.findByRole("tab", { name: "Workspaces" }));
      expect(screen.queryByText("hidden")).toBeNull();
      await press(row);
    };
    await switchTo(/read access in Review$/);
    expect(words().join()).toContain("Run access is unavailable");
    expect(screen.queryByRole("button", { name: /^Workflow:/ })).toBeNull();
    const last = daemon.sentTo("run.preflight").at(-1);
    expect(last?.params).toMatchObject({ base: "release/2.4", request: "Standalone request" });
    await user.keyboard("{Control>}{Enter}{/Control}");
    expect(starts(daemon)).toEqual([]);
    await switchTo(/run access in Team$/);
    expect(title()).toBe(`New run in ${PROJECT} from main`);
    expect(request().value).toBe("");
    const team = daemon.sentTo("run.preflight").at(-1)?.params;
    expect(team).toMatchObject({ workspace: "team", project: PROJECT, workflow: "acme/build" });
    expect(team).not.toHaveProperty("base");
    last?.reject(new Error("Standalone failure"));
    await settle();
    expect(screen.queryByText(/Standalone failure/)).toBeNull();
    await write("Team request");
    await press(PROJECT);
    await press("Leave workspace");
    expect(request().value).toBe("Standalone request");
    expect(title()).toBe(`New run in ${PROJECT} from release/2.4`);
    expect(daemon.sentTo("run.preflight").at(-1)?.params).not.toHaveProperty("workspace");
    await switchTo(/run access in Team$/);
    expect(request().value).toBe("Team request");
    await press("Start run");
    expect(starts(daemon)).toEqual([
      expect.objectContaining({ workspace: "team", project: PROJECT, request: "Team request" }),
    ]);
  });

  it("holds the start in maintenance and leads to the migration", async () => {
    const maintenance = { maintenance_reason: "a migration is pending" };
    const answers = { "daemon.status": () => ({ version: "0.1.0", ...maintenance }) };
    const { daemon, router } = await open("/new", {
      answers,
      person: { ...ADMIN, ...maintenance },
    });
    expect(words().join()).toContain("The daemon is in maintenance mode.");
    await press("Start run");
    expect(daemon.sent).toEqual([]);
    await press("Open Migration panel");
    expect(router.state.location.pathname).toBe("/daemon");
  });
});

describe("a correction", () => {
  const answers = { "run.get": () => STOPPED, "project.list": projects };
  const at = `/new?follows=${STOPPED.id}`;

  it("holds the stopped run's workflow and project, and starts from its request", async () => {
    const { daemon } = await open(at, { answers });
    expect(title()).toBe(`Run a correction in ${PROJECT} from main`);
    expect(request().value).toBe("Round refunds");
    const pill = screen.getByRole<HTMLButtonElement>("button", { name: "Workflow: tidy" });
    expect(pill.disabled).toBe(true);
    expect(screen.queryByRole("button", { name: PROJECT })).toBeNull();
    await correct(daemon);
    expect(starts(daemon)).toEqual([expect.objectContaining({ follows: STOPPED.id })]);
  });

  it.each(["stopped", "finished"] as const)(
    "locks a %s run to the recorded project and workspace",
    async (status) => {
      const original = {
        ...STOPPED,
        status,
        target: { project_id: "shop", workspace: "team" },
      };
      const { daemon } = await open(`${at}&workflow=ship`, {
        answers: {
          ...answers,
          "run.get": () => original,
          "workspace.list": () => ({
            items: [
              { id: "team", name: "Team", projects: ["shop"], project_access: { shop: "run" } },
            ],
          }),
        },
      });
      expect(title()).toContain(" in shop");
      expect(screen.queryByRole("button", { name: "shop" })).toBeNull();
      expect(screen.getByRole("button", { name: "Workflow: tidy" })).toBeTruthy();
      if (status === "finished") await write("A second request");
      await press("Start run");
      if (status === "stopped") await check(daemon);
      expect(starts(daemon)).toHaveLength(1);
      for (const { params } of daemon.sent) {
        expect(params).toMatchObject({
          follows: STOPPED.id,
          project: "shop",
          workspace: "team",
          workflow: "tidy",
        });
      }
    },
  );

  it("says why the daemon named no commit, and asks it again with the next try", async () => {
    const { daemon } = await open(at, { answers });
    await press("Start run");
    daemon.sentTo("run.preflight").at(-1)?.reject(new Error("the connection dropped"));
    await settle();
    expect(words().join()).toContain("The connection dropped.");
    expect(starts(daemon)).toEqual([]);
    await correct(daemon, "Try again");
    expect(starts(daemon)).toHaveLength(1);
  });

  it("sends one key with a start sent again, and another with the next correction", async () => {
    const { daemon } = await open(at, { answers });
    await correct(daemon);
    daemon.sentTo("run.start")[0]?.reject(new Error("the connection dropped"));
    await settle();
    await correct(daemon, "Try again");
    daemon.sentTo("run.start")[1]?.resolve(STARTED);
    await settle();
    const { idempotency_key: first } = starts(daemon)[0] ?? {};
    expect(first).toBeTruthy();
    expect(starts(daemon)[1]?.idempotency_key).toBe(first);

    cleanup();
    const next = await open(at, { answers });
    await correct(next.daemon);
    expect(starts(next.daemon)[0]?.idempotency_key).not.toBe(first);
  });

  it("ends in the same app with a draft of its own for the next correction", async () => {
    const { daemon, router } = await open(at, { answers });
    await write("Round refunds to the cent");
    await correct(daemon);
    daemon.sentTo("run.start")[0]?.resolve(STARTED);
    await settle();
    expect(router.state.location.pathname).toBe(`/runs/${STARTED.id}`);
    await act(() => router.navigate({ to: "/new", search: { follows: STOPPED.id } }));
    await settle();
    expect(request().value).toBe("Round refunds");
    await correct(daemon);
    const [first, second] = starts(daemon).map((params) => params.idempotency_key);
    expect(second).not.toBe(first);
  });
});

describe("a run that follows a finished one", () => {
  it("holds its workflow, asks for the next request and starts from its change", async () => {
    const finished = { ...STOPPED, status: "finished", branch: "yunta/round-refunds" } as RunView;
    const answers = { "run.get": () => finished };
    const { daemon } = await open(`/new?follows=${finished.id}`, { answers }, null);
    const [asked] = daemon.sentTo("run.preflight");
    expect(asked?.params).toMatchObject({ follows: finished.id });
    const follows = { run: finished.id, includes: finished.id };
    asked?.resolve({ ...reportOf(asked.params, "readiness", {}), follows });
    await settle();
    expect(title()).toBe(`Follow-up run in ${PROJECT} from yunta/round-refunds`);
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Workflow: tidy" }).disabled).toBe(
      true,
    );
    expect(request().value).toBe("");
    await write("Round credits too");
    await press("Start run");
    expect(starts(daemon)).toEqual([
      expect.objectContaining({ follows: finished.id, request: "Round credits too" }),
    ]);
  });
});

describe("whose draft is whose", () => {
  it("keeps distinct drafts even when two projects share a checkout", async () => {
    const { daemon } = await open("/new?workflow=tidy", { answers: { "project.list": projects } });
    await write("Round refunds");
    await press(PROJECT);
    const picker = within(await screen.findByRole("dialog", { name: "Switch project" }));
    fireEvent.keyDown(document.body, { key: "Enter", metaKey: true });
    expect(starts(daemon)).toHaveLength(0);
    expect(
      picker.getByRole("button", { name: /^Open payments-api \/code/, current: true }),
    ).toBeTruthy();
    await user.click(picker.getByRole("button", { name: /^Open payments-api \(default\)/ }));
    await settle();
    expect(request().value).toBe("");
    expect(daemon.sentTo("run.preflight").at(-1)?.params).not.toHaveProperty("project");
    await press("payments-api (default)");
    await press(/^Open payments-api \/code/);
    expect(request().value).toBe("Round refunds");
  });

  it("does not apply a workflow link to the next project while its own list is pending", async () => {
    let finish = (_: unknown) => {};
    const first = new Promise((resolve) => {
      finish = resolve;
    });
    const { daemon, router } = await open("/new?workflow=tidy", {
      answers: {
        "project.list": projects,
        "workflow.list": ({ project }) =>
          project === PROJECT ? first : { items: scriptSummaries() },
      },
    });
    await press(PROJECT);
    await user.click(await screen.findByRole("button", { name: /^Open shop / }));
    finish({ items: scriptSummaries() });
    await settle();
    expect(router.state.location.search).toEqual({});
    expect(screen.getByRole("button", { name: "Workflow: acme/build" })).toBeTruthy();
    expect(daemon.sentTo("run.preflight").at(-1)?.params).toMatchObject({
      project: "shop",
      workflow: "acme/build",
    });
  });

  it("focuses the request of a new target and returns to the trigger on the same target", async () => {
    await open("/new?workflow=tidy", { answers: { "project.list": projects } });
    await press(PROJECT);
    await press(/^Open shop /);
    expect(document.activeElement).toBe(request());
    await press("shop");
    await press(/^Open shop /);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "shop" }));
  });

  it("shows nobody what another person wrote", async () => {
    const { queries } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await act(async () => {
      queries.setQueryData(queryKeys.initialize, { ...ADMIN, actor_id: "bruno" });
    });
    await settle();
    expect(request().value).toBe("");
  });

  it("opens nothing when a start ends after the person left, and starts over empty", async () => {
    const { daemon, router } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await press("Start run");
    await follow("Go elsewhere");
    daemon.sentTo("run.start")[0]?.resolve(STARTED);
    await settle();
    expect(router.state.location.pathname).toBe("/work");
    await follow("Open New run");
    expect(request().value).toBe("");
  });

  it("keeps what they wrote when the start they left is refused, and asks about it again", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await press("Start run");
    await follow("Go elsewhere");
    const start = daemon.sentTo("run.start")[0];
    if (!start) throw new Error("nothing was started");
    start.reject(refusalOf(start.params, { issues: [NO_CLAUDE] }));
    await settle();
    const asked = daemon.sentTo("run.preflight").length;
    await follow("Open New run");
    expect(request().value).toBe("Round refunds");
    expect(daemon.sentTo("run.preflight").length).toBe(asked + 1);
  });
});

describe("a start that does not say whose it is", () => {
  const whose = new YuntaRpcError({
    code: "invalid",
    rule: "workspace_required",
    problem: "Several workspaces fit this request: `payments`, `shop`.",
    fix: "Say which one it is for.",
    data: { workspaces: ["payments", "shop"] },
  });

  it("does not retarget a correction when a refusal suggests another workspace", async () => {
    const { daemon } = await open(`/new?follows=${STOPPED.id}`, {
      answers: { "run.get": () => STOPPED },
    });
    await correct(daemon);
    daemon.sentTo("run.start")[0]?.reject(whose);
    await settle();
    expect(screen.queryByRole("button", { name: "Start in shop" })).toBeNull();
    await correct(daemon, "Try again");
    expect(starts(daemon)[1]).toEqual(starts(daemon)[0]);
  });

  it("offers the workspaces it can be for, starts in the one chosen, and asks the next time", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await press("Start run");
    daemon.sentTo("run.start")[0]?.reject(whose);
    await settle();
    expect(words().join()).toContain("Say which one it is for.");
    // The same start sent again would be refused the same way.
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Start in payments" }));

    await press("Start in shop");
    const [first, second] = starts(daemon);
    expect(second).toEqual({ ...first, workspace: "shop" });
    daemon.sentTo("run.start")[1]?.reject(new Error("the connection dropped"));
    await settle();
    await press("Try again");
    expect(starts(daemon)[2]?.workspace).toBe("shop");
    const run = { ...STOPPED, ...STARTED, status: "running" } as RunView;
    daemon.runs(run);
    daemon.sentTo("run.start")[2]?.resolve(run);
    await settle();

    // The next one can be somebody else's.
    await follow("Open New run");
    await write("Tidy the cart");
    await press("Start run");
    expect(starts(daemon)[3]).toMatchObject({ request: "Tidy the cart" });
    expect(starts(daemon)[3]).not.toHaveProperty("workspace");
  });
});

describe("a way out that leaves the screen", () => {
  it("leaves the way back, which asks again about what was held", async () => {
    const { daemon, router } = await open("/new?workflow=tidy", {}, { issues: [NO_AGENT_PROFILE] });
    await write("Round refunds");
    await press("Open agent settings");
    expect(router.state.location.pathname).toBe("/settings/project");
    expect(router.state.location.search).toEqual({ project: "payments-api" });
    expect(router.state.location.hash).toBe("profiles");
    expect(screen.getByText("Setup paused · tidy")).toBeTruthy();
    const asked = daemon.sentTo("run.preflight").length;
    await press("Recheck and continue");
    expect(router.state.location.pathname).toBe("/new");
    expect(request().value).toBe("Round refunds");
    expect(daemon.sentTo("run.preflight").length).toBe(asked + 1);
    expect(screen.queryByText("Setup paused · tidy")).toBeNull();
  });

  it("takes an assignment issue to its layer and leaves other configuration in Settings", async () => {
    const issue: PreflightIssue = {
      kind: { code: "workflow_invalid", rule: "agent_profile_binding" },
      message: "The assignment for reviewer is missing its profile.",
      fix: "Choose an agent profile for reviewer.",
      remediation: { kind: "edit_execution", scope: "person" },
    };
    const { router } = await open("/new?workflow=tidy", {}, { issues: [issue] });
    await press("Open agent settings");
    expect(router.state.location.pathname).toBe("/settings/person");
    expect(router.state.location.search).toEqual({});

    cleanup();
    const other: PreflightIssue = {
      ...issue,
      kind: { code: "missing_commands", commands: ["test"] },
      remediation: { kind: "edit_config", scope: "person" },
      message: "Missing test command.",
      fix: "Set a test command.",
    };
    const otherApp = await open("/new?workflow=tidy", {}, { issues: [other] });
    await press("Open Person Settings");
    expect(otherApp.router.state.location.pathname).toBe("/settings/person");
    expect(otherApp.router.state.location.search).toEqual({});
  });

  it("distinguishes the personal and project layers when both need a profile", async () => {
    const personal: PreflightIssue = {
      ...NO_AGENT_PROFILE,
      remediation: { kind: "edit_execution", scope: "person" },
    };
    const { router } = await open(
      "/new?workflow=tidy",
      {},
      { issues: [NO_AGENT_PROFILE, personal] },
    );
    expect(screen.getByRole("button", { name: "Open project agent settings" })).toBeTruthy();
    await press("Open personal agent settings");
    expect(router.state.location.pathname).toBe("/settings/person");
    expect(router.state.location.search).toEqual({});
  });

  it.each(["machine", "organization"])(
    "keeps a %s assignment problem visible without sending the person to a different layer",
    async (scope) => {
      const issue: PreflightIssue = {
        ...NO_AGENT_PROFILE,
        message: "The assignment for reviewer is missing its profile.",
        remediation: { kind: "edit_execution", scope },
      };
      await open("/new?workflow=tidy", {}, { issues: [issue] });
      expect(screen.getByText(issue.message)).toBeTruthy();
      expect(screen.queryByRole("button", { name: /agent settings/i })).toBeNull();
    },
  );

  it("distinguishes agent profiles from other settings when both need attention", async () => {
    const commands: PreflightIssue = {
      kind: { code: "missing_commands", commands: ["test"] },
      message: "Missing test command.",
      fix: "Set a test command.",
      remediation: { kind: "edit_config", scope: "project" },
    };
    const { router } = await open(
      "/new?workflow=tidy",
      {},
      { issues: [NO_AGENT_PROFILE, commands] },
    );
    expect(screen.getByRole("button", { name: "Open Project Settings" })).toBeTruthy();
    await press("Open agent settings");
    expect(router.state.location.pathname).toBe("/settings/project");
    expect(router.state.location.search).toEqual({ project: "payments-api" });
  });

  it("offers a way to fix a binding that disappears after preflight", async () => {
    const { daemon, router } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await press("Start run");
    daemon.sentTo("run.start")[0]?.reject(
      new YuntaRpcError({
        code: "invalid",
        rule: "agent_profile_binding",
        problem: "The assignment for reviewer is missing its profile.",
        fix: "Choose an agent profile for reviewer.",
        data: null,
      }),
    );
    await settle();
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
    await press("Open agent settings");
    expect(router.state.location.pathname).toBe("/settings/project");
    expect(router.state.location.search).toEqual({ project: "payments-api" });
    expect(router.state.location.hash).toBe("profiles");
  });

  it("comes back to the correction it was paused on", async () => {
    const answers = { "run.get": () => STOPPED };
    const at = `/new?follows=${STOPPED.id}`;
    const { router } = await open(at, { answers }, { issues: [NO_AGENT_PROFILE] });
    await press("Open agent settings");
    await press("Recheck and continue");
    expect(router.state.location.search).toEqual({ follows: STOPPED.id });
    expect(screen.queryByText("Setup paused · tidy")).toBeNull();
  });

  it("forgets what was held when the person discards the setup", async () => {
    await open("/new?workflow=tidy", {}, { issues: [NO_AGENT_PROFILE] });
    await write("Round refunds");
    await press("Open agent settings");
    await press("Discard setup");
    await follow("Open New run");
    await user.click(screen.getByRole("button", { name: /^Workflow: / }));
    await user.click(screen.getByRole("option", { name: /^tidy/ }));
    await settle();
    expect(request().value).toBe("");
  });
});

describe("the setup of a project", () => {
  const withNoWorkflow = (has_config: boolean) => ({
    "workflow.list": () => ({ items: [] }),
    "project.get": () => ({ ...SCRIPT.project, has_config }),
  });

  it("lets an admin read what it writes and set the project up in place", async () => {
    const init = vi.fn(({ dry_run }: Record<string, unknown>) => ({
      project: PROJECT,
      config_yaml: "version: 1\n",
      detected_providers: ["claude"],
      test_command: "npm test",
      wrote_config: !dry_run,
    }));
    const answers = { "project.init": init };
    const { daemon } = await open("/new?workflow=tidy", { answers }, { issues: [NOT_INITIALIZED] });
    expect(screen.getByText("npm test")).toBeTruthy();
    expect(init).toHaveBeenCalledWith({ dry_run: true, project: PROJECT });
    const asked = daemon.sentTo("run.preflight").length;
    await press("Initialize project config");
    expect(init).toHaveBeenCalledWith({ dry_run: false, project: PROJECT });
    expect(daemon.sentTo("run.preflight").length).toBe(asked + 1);
    await check(daemon);
    expect(within(screen.getByRole("main")).getByRole("status").textContent).toBe(
      "Initialized .yunta/config.yaml.",
    );
    expect(screen.queryByRole("button", { name: "Initialize project config" })).toBeNull();
  });

  it("tells anyone else whom to ask", async () => {
    await open("/new?workflow=tidy", { person: RUNNER }, { issues: [NOT_INITIALIZED] });
    expect(words().join()).toContain("Ask a project Admin to initialize .yunta/config.yaml.");
    expect(screen.queryByRole("button", { name: "Initialize project config" })).toBeNull();
  });

  it("offers it to a repository with no configuration and no workflow", async () => {
    const { daemon } = await open("/new", { answers: withNoWorkflow(false) });
    expect(words().join()).toContain("Repository is not initialized");
    expect(screen.queryByRole("button", { name: "Open Packs" })).toBeNull();
    Object.assign(daemon.answers, {
      "workflow.list": () => ({ items: scriptSummaries() }),
      "project.get": () => SCRIPT.project,
    });
    await press("Initialize project config");
    await check(daemon);
    expect(screen.getByRole("button", { name: "Workflow: acme/build" })).toBeTruthy();
    expect(words().join("")).toBe("");
  });

  it("leads to the packs from a project that is set up and has no workflow", async () => {
    const { router } = await open("/new", { answers: withNoWorkflow(true) });
    expect(words().join()).toContain("No workflows are available in this repository yet.");
    await press("Open Packs");
    expect(router.state.location.pathname).toBe("/packs");
  });

  it("shows why the workflows could not be read, and reads them again", async () => {
    const list = vi.fn<() => unknown>(() => {
      throw new YuntaRpcError({
        code: "invalid",
        rule: "config_invalid",
        problem: "Configuration is invalid.",
        fix: "fix line 3 of .yunta/config.yaml",
        data: null,
      });
    });
    await open("/new", { answers: { "workflow.list": list } });
    expect(words().join()).toContain("fix line 3 of .yunta/config.yaml");
    list.mockImplementation(() => ({ items: scriptSummaries() }));
    await press(/retry/i);
    expect(screen.getByRole("button", { name: "Workflow: acme/build" })).toBeTruthy();
  });
});

describe("under a hand and a keyboard", () => {
  it("picks the workflow the address asks for once, with the person in what it needs", async () => {
    const { router } = await open("/new?workflow=check");
    await act(() => router.navigate({ to: "/new", search: { workflow: "ship" } }));
    await settle();
    expect(screen.getByRole("button", { name: "Workflow: ship" })).toBeTruthy();
    expect(router.state.location.search).toEqual({});
    expect(document.activeElement).toBe(screen.getByRole("textbox", { name: "ticket" }));
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("finds a workflow from an empty text without leaving the keys", async () => {
    await open("/new");
    await user.type(request(), "/");
    const search = screen.getByRole("combobox", { name: "Find a workflow" });
    expect(document.activeElement).toBe(search);
    await user.type(search, "ti{ArrowDown}{ArrowUp}{Enter}");
    await settle();
    expect(screen.getByRole("button", { name: "Workflow: tidy" })).toBeTruthy();
    expect(document.activeElement).toBe(request());
    expect(request().value).toBe("");
    await user.type(request(), "a/b");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("closes a picker with Escape and goes back to the pill that opened it", async () => {
    await open("/new");
    const pill = screen.getByRole("button", { name: /^Workflow: / });
    await user.click(pill);
    await user.keyboard("{Escape}");
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(pill);
  });

  /** The picker of models, opened by the keys on its pill. */
  async function openModels() {
    const pill = screen.getByRole("button", { name: /^Model: / });
    pill.focus();
    await user.keyboard("{Enter}");
    return pill;
  }

  it("opens the models on the one in force, and picks and starts with the keys alone", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await write("Round refunds");
    const pill = await openModels();
    const models = screen.getByRole("radiogroup", { name: "Model" });
    const inForce = within(models).getByRole("radio", { name: /^Opus 5.6/ });
    expect(document.activeElement).toBe(inForce);
    expect(inForce.getAttribute("aria-checked")).toBe("true");
    await user.keyboard("{ArrowDown}{ArrowRight}{Enter}");
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(pill);
    expect(pill.textContent).toContain("Sonnet 5.6 · Extra high");
    await user.keyboard("{Meta>}{Enter}{/Meta}");
    await settle();
    expect(starts(daemon)).toEqual([
      expect.objectContaining({
        models: [
          { role: "reviewer", provider: "claude", model: "claude-sonnet-5-6", effort: "xhigh" },
        ],
      }),
    ]);
  });

  it("goes back from the models of a step, and then closes, with Escape", async () => {
    await open("/new");
    const pill = await openModels();
    screen.getByRole("button", { name: /^implement: / }).focus();
    await user.keyboard("{Enter}");
    expect(screen.getByRole("heading", { name: "implement" })).toBeTruthy();
    await user.keyboard("{Escape}");
    expect(screen.getByRole("heading", { name: "Models" })).toBeTruthy();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: /^implement: / }));
    await user.keyboard("{Escape}");
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(pill);
  });

  it("keeps the profile of a step on a model override, and leaves a shared pick unnamed", async () => {
    const { daemon } = await open("/new", {}, null);
    const asked = daemon.sentTo("run.preflight").at(-1);
    if (!asked) throw new Error("no check to answer");
    const report = reportOf(asked.params, "readiness", {});
    const builder = report.execution?.agent_profiles.find(({ name }) => name === "builder");
    if (!builder) throw new Error("the workflow needs a builder");
    builder.icon = "fox";
    asked.resolve(report);
    await settle();
    await openModels();
    const row = () => screen.getByRole("button", { name: /^implement: / });
    expect(within(row()).getByText("builder")).toBeTruthy();
    expect(row().querySelector('[data-face="fox"]')).toBeTruthy();
    expect(
      screen.getByRole("button", { name: /^All steps:/ }).querySelector("[data-face]"),
    ).toBeNull();
    await user.click(row());
    const picker = within(screen.getByRole("dialog", { name: "Model" }));
    expect(picker.getByText("builder")).toBeTruthy();
    await user.click(picker.getByRole("radio", { name: /^Opus 5.6/ }));
    await user.click(picker.getByRole("button", { name: "Back to every step" }));
    expect(row().textContent).toContain("Opus 5.6");
    expect(row().querySelector('[data-face="fox"]')).toBeTruthy();
  });

  it("shows each role's source and model without exposing the workflow's private key", async () => {
    const { daemon } = await open("/new", {}, null);
    const asked = daemon.sentTo("run.preflight").at(-1);
    if (!asked) throw new Error("no check to answer");
    const report = reportOf(asked.params, "readiness", {});
    const plan = report.execution;
    const builder = plan?.agent_profiles.find(({ name }) => name === "builder");
    const reviewer = plan?.agent_profiles.find(({ name }) => name === "reviewer");
    if (!plan || !builder || !reviewer) throw new Error("expected the build plan");
    const privateName = "workflow-role-1";
    plan.agent_profiles.push({ ...reviewer, name: "auditor", icon: "owl" });
    plan.agent_profiles.push({ ...builder, name: privateName, workflow_role: "builder" });
    for (const seat of plan.steps.flatMap((step) => step.seats)) {
      if (seat.agent_profile === "reviewer") {
        seat.binding = { role: seat.agent_profile, source: "project" };
        seat.agent_profile = "auditor";
      } else if (seat.agent_profile === "builder") {
        seat.binding = { role: seat.agent_profile, source: "workflow" };
        seat.agent_profile = privateName;
      }
    }
    asked.resolve(report);
    await settle();
    const preview = screen.getByRole("list", { name: "Workflow roles" });
    expect(preview.textContent).toMatch(/reviewer.*auditor.*project assignment.*Opus 5.6/);
    expect(preview.textContent).toMatch(/builder.*workflow default.*GPT 6.2 Sol/);
    await openModels();
    const review = screen.getByRole("button", { name: /^plan, review: / });
    expect(review.getAttribute("aria-label")).toMatch(/reviewer.*auditor.*project assignment/);
    expect(review.querySelector('[data-face="owl"]')).toBeTruthy();
    const implement = screen.getByRole("button", { name: /^implement: / });
    expect(implement.textContent).toMatch(/builder.*workflow default/);
    expect(document.body.innerHTML).not.toContain(privateName);
    await user.click(review);
    const assigned = within(screen.getByRole("dialog", { name: "Model" }));
    expect(assigned.getByText("Assigned model")).toBeTruthy();
    expect(assigned.queryByText("Workflow default")).toBeNull();
    await user.click(assigned.getByRole("button", { name: "Back to every step" }));
    await user.click(screen.getByRole("button", { name: /^implement: / }));
    const picker = within(screen.getByRole("dialog", { name: "Model" }));
    expect(picker.getByText(/workflow default/)).toBeTruthy();
    expect(document.body.innerHTML).not.toContain(privateName);
    await user.click(picker.getByRole("radio", { name: /^Haiku 5.5/ }));
    await user.keyboard("{Escape}{Escape}");
    await settle();
    expect(preview.textContent).toMatch(/builder.*workflow default.*Haiku 5.5/);
    expect(daemon.sentTo("run.preflight").at(-1)?.params.models).toEqual([
      expect.objectContaining({ role: "builder", model: "claude-haiku-5-5" }),
    ]);
  });

  // The mark of a CLI is a drawing, so a screen reader hears the provider in words.
  it("tells a screen reader the provider in words", async () => {
    await open("/new?workflow=tidy");
    const pill = await openModels();
    expect(pill.getAttribute("aria-label")).toBe("Model: Opus 5.6, High effort, Claude Code");
    for (const mark of document.querySelectorAll(".provider-mark")) {
      expect(mark.getAttribute("aria-hidden")).toBe("true");
    }
    await user.click(screen.getByRole("radio", { name: /^GPT 6.2 Sol/ }));
    expect(pill.getAttribute("aria-label")).toBe("Model: GPT 6.2 Sol, High effort, Codex");
    expect(pill.dataset.pill).toBe("changed");
  });

  it("names the start keys and starts from the request with Control and Enter", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    const button = screen.getByRole("button", { name: "Start run" });
    expect(button.getAttribute("aria-keyshortcuts")).toBe("Control+Enter Meta+Enter");
    await write("Round refunds");
    await user.keyboard("{Control>}{Enter}{/Control}");
    await settle();
    expect(starts(daemon)).toEqual([expect.objectContaining({ request: "Round refunds" })]);
  });

  it("starts from inside a picker with the start keys", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await user.click(screen.getByRole("button", { name: /^Workflow: / }));
    await user.keyboard("{Meta>}{Enter}{/Meta}");
    await settle();
    expect(starts(daemon)).toHaveLength(1);
  });

  // There is no workflow to start yet, and a button that looks ready would swallow the press.
  it("keeps the start off until the workflows arrive", async () => {
    let arrive = (_: unknown) => {};
    const listed = new Promise((resolve) => {
      arrive = resolve;
    });
    const { daemon } = await open("/new", { answers: { "workflow.list": () => listed } });
    await write("Round refunds");
    const isOff = () => {
      const button = screen.getByRole("button", { name: "Start run" });
      return button.getAttribute("aria-disabled") === "true";
    };
    expect(within(screen.getByRole("main")).getByRole("status").textContent).toBe(
      "Loading workflows…",
    );
    expect(isOff()).toBe(true);
    await press("Start run");
    expect(starts(daemon)).toEqual([]);
    arrive({ items: scriptSummaries() });
    await settle();
    expect(isOff()).toBe(false);
    await press("Start run");
    expect(starts(daemon)).toEqual([expect.objectContaining({ request: "Round refunds" })]);
  });

  /** Presses the start of a text with `press` while the workflows arrive, and does not let go. */
  async function pressAsTheyArrive(
    press: (button: HTMLElement) => unknown = fireEvent.pointerDown,
  ) {
    let arrive = (_: unknown) => {};
    const listed = new Promise((resolve) => {
      arrive = resolve;
    });
    const app = await open("/new", { answers: { "workflow.list": () => listed } });
    await write("Round refunds");
    const button = screen.getByRole("button", { name: "Start run" });
    press(button);
    arrive({ items: scriptSummaries() });
    await settle();
    return { ...app, button };
  }

  // The press began on a start that was off, and its click would send the first workflow of a list
  // nobody saw. A menu can open over a press that still ends in a click, and a key held down is one
  // press however many times it repeats.
  it.each<[string, (button: HTMLElement) => unknown, (button: HTMLElement) => unknown]>([
    ["a pointer", fireEvent.pointerDown, fireEvent.click],
    [
      "a pointer a menu opened over",
      (button) => {
        fireEvent.pointerDown(button);
        fireEvent.contextMenu(button);
      },
      fireEvent.click,
    ],
    ["the space bar", (button) => fireEvent.keyDown(button, { key: " " }), fireEvent.click],
    [
      "the enter key",
      (button) => fireEvent.keyDown(button, { key: "Enter" }) && fireEvent.click(button),
      (button) =>
        fireEvent.keyDown(button, { key: "Enter", repeat: true }) && fireEvent.click(button),
    ],
    [
      "the start keys",
      () => fireEvent.keyDown(request(), { key: "Enter", metaKey: true }),
      () => fireEvent.keyDown(request(), { key: "Enter", metaKey: true, repeat: true }),
    ],
  ])("starts nothing when the workflows arrive during a press of %s", async (_, hold, end) => {
    const { daemon, button } = await pressAsTheyArrive(hold);
    fireEvent.pointerUp(button);
    end(button);
    await settle();
    expect(starts(daemon)).toEqual([]);
    expect(button.getAttribute("aria-disabled")).toBe("false");
    await press("Start run");
    expect(starts(daemon)).toEqual([expect.objectContaining({ request: "Round refunds" })]);
  });

  // A person who holds Tab walks through every control, this one included.
  it("lets a held Tab leave the start", async () => {
    await open("/new");
    const button = screen.getByRole("button", { name: "Start run" });
    expect(fireEvent.keyDown(button, { key: "Tab", repeat: true })).toBe(true);
  });

  // The system can take a press, and the page never hears its end. What waits for that end would
  // wait for good, and the next press would find the start off.
  it.each<[string, (router: ReturnType<typeof renderApp>["router"]) => unknown]>([
    ["a menu opens over it", () => fireEvent.contextMenu(document.body)],
    ["another window comes to the front", () => fireEvent.blur(window)],
    ["the screen gives way to another", (router) => router.navigate({ to: "/work" })],
  ])("ends a press when %s", async (_, take) => {
    const { daemon, router } = await pressAsTheyArrive();
    await act(async () => {
      await take(router);
    });
    await settle();
    await act(() => router.navigate({ to: "/new" }));
    await settle();
    await press("Start run");
    expect(starts(daemon)).toEqual([expect.objectContaining({ request: "Round refunds" })]);
  });

  // A notice that lands between the press and its click would move the button from under it.
  it("keeps an answer back while the start is pressed", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await write("Round refunds");
    await user.tab();
    await settle();
    const button = screen.getByRole("button", { name: "Start run" });
    fireEvent.pointerDown(button);
    await check(daemon, { issues: [NO_CLAUDE] });
    expect(words().join()).not.toContain("claude");
    fireEvent.pointerUp(button);
    fireEvent.click(button);
    await settle();
    expect(starts(daemon)).toHaveLength(1);
  });

  it("opens the pickers as sheets on a narrow screen and beside their pills on a wide one", async () => {
    for (const [width, sheet] of [
      [390, true],
      [1440, false],
    ] as const) {
      onScreenOf(width);
      await open("/new");
      await user.click(screen.getByRole("button", { name: /^Workflow: / }));
      expect(screen.getByRole("dialog").classList.contains("picker-sheet")).toBe(sheet);
      cleanup();
    }
  });
});

describe("the limit of a run", () => {
  const pill = () => screen.getByRole("button", { name: /^Limit: / });
  const amount = (name: "Cost" | "Tokens") => screen.getByRole("textbox", { name });
  const checked = (daemon: DaemonStub) => daemon.sentTo("run.preflight").at(-1)?.params;

  it("is written by cost and by tokens, and goes with the start, with the keys alone", async () => {
    const { daemon } = await open("/new");
    await write("Round refunds");
    pill().focus();
    await user.keyboard("{Enter}");
    expect(document.activeElement).toBe(amount("Cost"));
    await user.keyboard("$15");
    await user.tab();
    expect(document.activeElement).toBe(amount("Tokens"));
    await user.keyboard("40M{Enter}");
    await settle();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(pill());
    await user.keyboard("{Meta>}{Enter}{/Meta}");
    await settle();
    expect(starts(daemon)).toEqual([
      expect.objectContaining({ limit: { cost: "$15", tokens: "40M" } }),
    ]);
  });

  // The field goes with its picker, and React hears nothing of a focus lost that way.
  it.each([
    [1440, "Escape", () => user.keyboard("{Escape}")],
    [1440, "Enter", () => user.keyboard("{Enter}")],
    [390, "Escape", () => user.keyboard("{Escape}")],
    [390, "Done", () => user.click(screen.getByRole("button", { name: "Done" }))],
  ])("checks the amount once when, %i pixels wide, %s closes it", async (width, _, close) => {
    onScreenOf(width);
    const { daemon } = await open("/new");
    await user.click(pill());
    expect(document.activeElement, "it opens on the first amount").toBe(amount("Cost"));
    await user.keyboard("$15");
    await close();
    await settle();
    expect(daemon.sentTo("run.preflight")).toHaveLength(2);
    expect(checked(daemon)).toMatchObject({ limit: { cost: "$15" } });
    await check(daemon, { limit: { cost: "15" }, limit_from: { cost: "person" } });
    expect(pill().textContent).toBe("$15 limit");
  });

  it("has an option checked too when Escape closes the picker over it", async () => {
    const { daemon } = await open("/new?workflow=tidy");
    await user.click(screen.getByRole("button", { name: /^Options: / }));
    await user.type(screen.getByRole("textbox", { name: "scope" }), "src/refunds");
    await user.keyboard("{Escape}");
    await settle();
    expect(checked(daemon)).toMatchObject({ inputs: { scope: "src/refunds" } });
  });

  it("can be written while nothing says what the last runs used, and asks for it again", async () => {
    let answer: () => unknown = () => {
      throw new Error("the daemon is busy");
    };
    await open("/new", { answers: { "workflow.usage": () => answer() } });
    await user.click(pill());
    await settle();
    expect(amount("Cost")).toBeTruthy();
    expect(screen.queryByRole("figure")).toBeNull();
    await user.keyboard("{Escape}");
    await settle();
    answer = () => scriptUsage("acme/build");
    await user.click(pill());
    await settle();
    expect(screen.getByRole("figure").textContent).toContain("What the last 3 runs of acme/build");
  });
});
