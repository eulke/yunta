// @vitest-environment jsdom
// Runs the start form's script, `crates/testkit/data/start_form_script.json`, on the web: each case
// on a fresh app, each person step as the clicks and keys a person makes, each daemon step as the
// answer to the request the form sent, and each observation read from what the page shows and
// what a screen reader is told.
//
// How the steps map:
//
// - `open` opens the form from a page that remembers the workflow, as a page does after a visit;
//   `close` chooses Cancel; `reopen` closes the form when it is open and opens it again.
// - `type` opens the disclosure a field sits in, clicks the field, clears it and types the text;
//   `commit` presses Tab, which leaves the field.
// - `choose` clicks the value: one radio of a choice of two, or one option of a list.
// - `start` clicks Start run; when it sends nothing, the button must say why in one line.
// - `switch_workflow` picks the workflow in the Workflow list.
// - On a control that takes no input, as every field does while a start is in flight, a step does
//   what a person can: it clicks the control and presses the keys, and asserts nothing about them.
// - A report answers the newest `run.preflight`, a late report the one sent before it; a refusal
//   and a started run answer the newest `run.start`. `workflow.list`, `workflow.graph` and `workflow.get` are
//   answered from the script as they are sent.
// - The `*_sent` steps read what the daemon receives: the parameters of the call. A `run.start`
//   asks for the answer as soon as the run exists.
// - `field_says` reads the words a field's `aria-errormessage` names, `status` the readiness
//   status, `blocker_says` the preflight checks region, and `focused` the focused element.
//   `start_offered` reads `aria-disabled` on Start run, which never leaves the Tab order.
//
// Reached by: `crates/testkit/data/start_form_script.json`, `crates/protocol/src/views.rs`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import {
  type DaemonStatusView,
  type InitializeResult,
  PREFLIGHT_REFUSAL_RULE,
  PROTOCOL_VERSION,
  type PreflightIssue,
  type PreflightIssueKind,
  type PreflightMode,
  type PreflightReport,
  type WorkflowInputView,
} from "../../protocol/generated";
import { StartRunDialog } from "./StartRunDialog";
import { REQUEST_FIELD, StartDraftsProvider, useStartDraft } from "./startRunForm";

type Step =
  | { step: "open"; workflow: string }
  | { step: "type"; field: string; text: string }
  | { step: "commit"; field: string }
  | { step: "choose"; field: string; value: string }
  | { step: "start" }
  | { step: "close" }
  | { step: "reopen" }
  | { step: "switch_workflow"; workflow: string }
  | { step: "report"; mode: PreflightMode; issues: PreflightIssue[] }
  | { step: "late_report"; mode: PreflightMode; issues: PreflightIssue[] }
  | { step: "refuse_start"; issues: PreflightIssue[] }
  | { step: "run_started" }
  | {
      step: "preflight_sent";
      workflow: string;
      mode: PreflightMode;
      request: string | null;
      inputs: Record<string, string>;
    }
  | { step: "start_sent"; workflow: string; request: string | null; inputs: Record<string, string> }
  | { step: "nothing_sent" }
  | { step: "field_shows"; field: string; text: string }
  | { step: "field_says"; field: string; words: string | null }
  | { step: "blocker_says"; words: string }
  | { step: "status"; words: string }
  | { step: "start_offered"; offered: boolean }
  | { step: "offers_provider_check"; offered: boolean }
  | { step: "focused"; field: string }
  | { step: "form_open"; open: boolean };

interface StartFormScript {
  workflows: { name: string; description: string; inputs: WorkflowInputView[] }[];
  cases: { name: string; rule: string; steps: Step[] }[];
}

const SCRIPT = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../crates/testkit/data/start_form_script.json",
    ),
    "utf8",
  ),
) as StartFormScript;

/** The base commit every report the script gives names, as the Rust drivers' reports do. */
const BASE_SHA = "abc1234";

/** Turns of the event loop a step waits for: the form's queries, renders and effects chain. */
const SETTLE_TURNS = 12;

/** The issues the caller fixes by changing the request, which make a refusal `invalid`. */
const CALLER_ERRORS: ReadonlySet<PreflightIssueKind["code"]> = new Set([
  "workflow_not_found",
  "input_missing",
  "input_invalid",
  "override_invalid",
]);

const ADMIN: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 10,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const RUN_ID = "01JSCRIPTRUN000000000000001";

interface Pending {
  params: Record<string, unknown>;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
  answered: boolean;
}

interface Sent {
  method: "run.preflight" | "run.start";
  params: Record<string, unknown>;
}

function report(workflow: string, mode: PreflightMode, issues: PreflightIssue[]): PreflightReport {
  return {
    mode,
    ok: issues.length === 0,
    workflow,
    base_sha: BASE_SHA,
    warnings: [],
    issues,
    project_initialized: true,
    inputs: SCRIPT.workflows.find((candidate) => candidate.name === workflow)?.inputs ?? [],
  };
}

/** The error the daemon refuses a start of `workflow` with: its launch report as data. */
function refusal(workflow: string, issues: PreflightIssue[]): YuntaRpcError {
  const leading = issues.find((issue) => issue.kind.code === "policy_denied") ?? issues[0];
  if (!leading) {
    throw new Error("a refusal has an issue");
  }
  return new YuntaRpcError({
    code: issues.some((issue) => CALLER_ERRORS.has(issue.kind.code)) ? "invalid" : "refused",
    rule: PREFLIGHT_REFUSAL_RULE,
    fix: leading.fix,
    data: report(workflow, "launch", issues),
  });
}

/** Text `user.type` types as written: `{` and `[` open key names unless doubled. */
function typed(text: string): string {
  return text.replaceAll("{", "{{").replaceAll("[", "[[");
}

async function settle() {
  for (let turn = 0; turn < SETTLE_TURNS; turn += 1) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
}

/** A page that opens the start form, as Today, Work and the command palette do. */
function Host() {
  const [open, setOpen] = useState(false);
  const { update } = useStartDraft(null);
  return (
    <>
      {SCRIPT.workflows.map((workflow) => (
        <button
          key={workflow.name}
          type="button"
          onClick={() => {
            update((held) => ({ ...held, workflow: workflow.name }));
            setOpen(true);
          }}
        >
          {`Open the start form on ${workflow.name}`}
        </button>
      ))}
      <button type="button" onClick={() => setOpen(true)}>
        Open the start form
      </button>
      {open ? <StartRunDialog open onOpenChange={setOpen} /> : null}
    </>
  );
}

function renderApp() {
  const rootRoute = createRootRoute({ component: Host });
  const leaf = (path: string) =>
    createRoute({ getParentRoute: () => rootRoute, path, component: () => null });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      leaf("/today"),
      leaf("/runs/$runId"),
      leaf("/providers"),
      leaf("/settings/$scope"),
      leaf("/daemon"),
      leaf("/editor"),
      leaf("/packs"),
    ]),
    history: createMemoryHistory({ initialEntries: ["/today"] }),
  });
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <QueryClientProvider client={queryClient}>
      <StartDraftsProvider>
        <RouterProvider router={router} />
      </StartDraftsProvider>
    </QueryClientProvider>,
  );
}

class Driver {
  readonly user = userEvent.setup({ delay: null });
  readonly sent: Sent[] = [];
  readonly unexpected: string[] = [];
  readonly preflights: Pending[] = [];
  newestStart: Pending | null = null;

  constructor() {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN);
    vi.spyOn(yuntaClient, "call").mockImplementation(((method: string, params: unknown) => {
      const given = (params ?? {}) as Record<string, unknown>;
      switch (method) {
        case "daemon.status":
          return Promise.resolve(READY_STATUS);
        case "workflow.list":
          return Promise.resolve({
            items: SCRIPT.workflows.map((workflow) => ({
              name: workflow.name,
              place: { kind: "project" },
              description: workflow.description,
              node_count: 1,
            })),
          });
        case "workflow.graph": {
          const workflow = SCRIPT.workflows.find((candidate) => candidate.name === given.workflow);
          if (!workflow || given.run_id !== null) {
            this.unexpected.push(method);
            return Promise.reject(new Error("Unknown workflow preview"));
          }
          return Promise.resolve({
            workflow: workflow.name,
            nodes: [{ id: `check-${workflow.name}`, kind: "command", standby: false }],
            edges: [],
          });
        }
        case "workflow.get": {
          const workflow = SCRIPT.workflows.find((candidate) => candidate.name === given.name);
          return workflow
            ? Promise.resolve({
                name: workflow.name,
                place: { kind: "project" },
                source: "version: 1\n",
                revision: `${workflow.name}-revision`,
                inputs: workflow.inputs,
                gates: {},
              })
            : Promise.reject(new Error(`no workflow ${String(given.name)}`));
        }
        case "run.preflight":
        case "run.start":
          return new Promise((resolve, reject) => {
            const pending: Pending = { params: given, resolve, reject, answered: false };
            this.sent.push({ method, params: given });
            if (method === "run.preflight") {
              this.preflights.push(pending);
            } else {
              this.newestStart = pending;
            }
          });
        default:
          this.unexpected.push(method);
          return Promise.reject(new Error(`no step answers ${method}`));
      }
    }) as typeof yuntaClient.call);
  }

  dialog(): HTMLElement {
    return screen.getByRole("dialog", { name: "Start a run" });
  }

  field(field: string): HTMLElement {
    const dialog = within(this.dialog());
    if (field === REQUEST_FIELD) {
      return dialog.getByRole("textbox", { name: /^Request/ });
    }
    const found =
      dialog.queryByRole("radiogroup", { name: field }) ??
      dialog.queryByRole("combobox", { name: field }) ??
      dialog.queryByRole("textbox", { name: field });
    if (!found) {
      throw new Error(`no field paints \`${field}\``);
    }
    return found;
  }

  shows(field: string): string {
    const element = this.field(field);
    if (element.getAttribute("role") === "radiogroup") {
      return element.querySelector<HTMLInputElement>("input:checked")?.value ?? "";
    }
    return (element as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement).value;
  }

  says(field: string): string | null {
    const element = this.field(field);
    const id = element.getAttribute("aria-errormessage");
    if (!id) {
      expect(
        element.getAttribute("aria-invalid"),
        `\`${field}\` is invalid with no words`,
      ).not.toBe("true");
      return null;
    }
    expect(element.getAttribute("aria-invalid")).toBe("true");
    expect(element.getAttribute("aria-describedby")?.split(" ")).toContain(id);
    return document.getElementById(id)?.textContent ?? null;
  }

  /** Start run, which stays in the Tab order whether or not it is offered. */
  startButton(): HTMLButtonElement {
    const button = within(this.dialog()).getByRole<HTMLButtonElement>("button", {
      name: /^(Start run|Starting…)$/,
    });
    expect(button.disabled, "Start run leaves the Tab order").toBe(false);
    return button;
  }

  /** Whether `element` takes what a person types or picks. */
  takesInput(element: HTMLElement): boolean {
    const control =
      element.getAttribute("role") === "radiogroup" ? element.querySelector("input") : element;
    return !(control as HTMLInputElement | null)?.disabled;
  }

  async reveal(element: HTMLElement) {
    const details = element.closest("details");
    if (details && !details.open) {
      const summary = details.querySelector("summary");
      if (!summary) {
        throw new Error("a disclosure without a summary");
      }
      await this.user.click(summary);
      await settle();
      expect(details.open, "the disclosure opens").toBe(true);
    }
  }

  answer(pending: Pending | null, what: string): Pending {
    if (!pending || pending.answered) {
      throw new Error(`no ${what} to answer`);
    }
    pending.answered = true;
    return pending;
  }

  take(method: Sent["method"]): Record<string, unknown> {
    const next = this.sent.shift();
    if (next?.method !== method) {
      throw new Error(`expected a ${method}, the form sent ${JSON.stringify(next ?? null)}`);
    }
    return next.params;
  }

  async run(step: Step) {
    switch (step.step) {
      case "open": {
        expect(screen.queryByRole("dialog"), "the form is already open").toBeNull();
        await this.user.click(
          screen.getByRole("button", { name: `Open the start form on ${step.workflow}` }),
        );
        break;
      }
      case "type": {
        const element = this.field(step.field);
        await this.reveal(element);
        const free = this.takesInput(element);
        await this.user.click(element);
        // user-event refuses to clear a field that takes no text; a person's keys go nowhere.
        if (free) {
          await this.user.clear(element);
        }
        if (step.text.length > 0) {
          await this.user.type(element, typed(step.text), { skipClick: true });
        }
        if (free) {
          expect(document.activeElement, `\`${step.field}\` keeps the focus`).toBe(element);
          expect(this.shows(step.field)).toBe(step.text);
        }
        break;
      }
      case "commit": {
        const element = this.field(step.field);
        const free = this.takesInput(element);
        if (free) {
          expect(document.activeElement, `not typing into \`${step.field}\``).toBe(element);
        }
        await this.user.tab();
        if (free) {
          expect(document.activeElement, `Tab stays in \`${step.field}\``).not.toBe(element);
        }
        break;
      }
      case "choose": {
        const element = this.field(step.field);
        await this.reveal(element);
        const free = this.takesInput(element);
        if (element.getAttribute("role") === "radiogroup") {
          await this.user.click(within(element).getByRole("radio", { name: step.value }));
        } else if (free) {
          await this.user.selectOptions(element, step.value);
        } else {
          // A list that takes no choice does not open, so the person has no option to click.
          await this.user.click(element);
        }
        await settle();
        if (free) {
          expect(this.shows(step.field), `one action chooses \`${step.value}\``).toBe(step.value);
        }
        break;
      }
      case "start": {
        const before = this.sent.length;
        const button = this.startButton();
        await this.user.click(button);
        await settle();
        if (this.sent.length === before) {
          const why = button.getAttribute("aria-describedby");
          const words = why ? (document.getElementById(why)?.textContent ?? "") : "";
          expect(
            button.getAttribute("aria-disabled"),
            "Start run sent nothing but is offered",
          ).toBe("true");
          expect(words.length > 0 && !words.includes("\n"), `Start run said ${words}`).toBe(true);
        }
        break;
      }
      case "close": {
        await this.user.click(within(this.dialog()).getByRole("button", { name: "Cancel" }));
        break;
      }
      case "reopen": {
        if (screen.queryByRole("dialog")) {
          await this.user.click(within(this.dialog()).getByRole("button", { name: "Cancel" }));
          await settle();
        }
        await this.user.click(screen.getByRole("button", { name: "Open the start form" }));
        break;
      }
      case "switch_workflow": {
        const list = within(this.dialog()).getByRole("combobox", { name: "Workflow" });
        if (this.takesInput(list)) {
          await this.user.selectOptions(list, step.workflow);
          const preview = await screen.findByRole("region", { name: "Workflow steps" });
          await within(preview).findByText(`check-${step.workflow}`);
        } else {
          await this.user.click(list);
        }
        break;
      }
      case "report":
      case "late_report": {
        const back = step.step === "report" ? 1 : 2;
        const pending = this.answer(this.preflights.at(-back) ?? null, `run.preflight ${back}`);
        pending.resolve(report(String(pending.params.workflow), step.mode, step.issues));
        break;
      }
      case "refuse_start": {
        const pending = this.answer(this.newestStart, "run.start");
        pending.reject(refusal(String(pending.params.workflow), step.issues));
        break;
      }
      case "run_started": {
        const pending = this.answer(this.newestStart, "run.start");
        pending.resolve({ id: RUN_ID, workflow: pending.params.workflow });
        break;
      }
      case "preflight_sent": {
        await settle();
        const params = this.take("run.preflight");
        expect({
          workflow: params.workflow,
          mode: params.mode,
          request: params.request ?? null,
          inputs: params.inputs ?? {},
        }).toEqual({
          workflow: step.workflow,
          mode: step.mode,
          request: step.request,
          inputs: step.inputs,
        });
        break;
      }
      case "start_sent": {
        await settle();
        const params = this.take("run.start");
        expect({
          workflow: params.workflow,
          request: params.request ?? null,
          inputs: params.inputs ?? {},
          return_after_commit: params.return_after_commit,
        }).toEqual({
          workflow: step.workflow,
          request: step.request,
          inputs: step.inputs,
          return_after_commit: true,
        });
        break;
      }
      case "nothing_sent": {
        await settle();
        expect(this.sent).toEqual([]);
        break;
      }
      case "field_shows": {
        expect(this.shows(step.field), `\`${step.field}\` shows`).toBe(step.text);
        break;
      }
      case "field_says": {
        expect(this.says(step.field), `words at \`${step.field}\``).toBe(step.words);
        break;
      }
      case "blocker_says": {
        const blockers = within(this.dialog()).getByRole("alert", { name: "Preflight checks" });
        expect(blockers.textContent).toContain(step.words);
        break;
      }
      case "status": {
        const line = within(this.dialog()).getByText(`Status: ${step.words}`);
        expect(line.closest('[role="status"]'), "the status is a live region").not.toBeNull();
        break;
      }
      case "start_offered": {
        const withheld = this.startButton().getAttribute("aria-disabled") === "true";
        expect(withheld, "Start run is withheld").toBe(!step.offered);
        break;
      }
      case "offers_provider_check": {
        const offer = within(this.dialog()).queryByRole("button", { name: "Open Providers" });
        expect(offer !== null, "Open Providers is offered").toBe(step.offered);
        break;
      }
      case "focused": {
        const element = this.field(step.field);
        expect(element.contains(document.activeElement), `focus is on \`${step.field}\``).toBe(
          true,
        );
        break;
      }
      case "form_open": {
        expect(screen.queryByRole("dialog", { name: "Start a run" }) !== null).toBe(step.open);
        break;
      }
      default: {
        const unknown: never = step;
        throw new Error(`no step ${JSON.stringify(unknown)}`);
      }
    }
    await settle();
  }
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("the start form's script", () => {
  it.each(SCRIPT.cases.map((scriptCase) => [scriptCase.name, scriptCase] as const))(
    "%s",
    async (_name, scriptCase) => {
      const driver = new Driver();
      renderApp();
      await settle();
      for (const [index, step] of scriptCase.steps.entries()) {
        try {
          await driver.run(step);
        } catch (failure) {
          throw new Error(
            `step ${index + 1} ${JSON.stringify(step)}: ${failure instanceof Error ? failure.message : String(failure)}`,
          );
        }
      }
      expect(driver.sent, "the case ends with requests it does not state").toEqual([]);
      expect(driver.unexpected, "the form called methods no step answers").toEqual([]);
    },
  );
});
