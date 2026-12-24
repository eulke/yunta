// @vitest-environment jsdom
// Runs the New run script on the rendered screen: each case on a fresh app, each person step as
// the clicks and keys a person makes, each daemon step as the answer to the request the screen
// sent, and each observation read from what the page shows and what a screen reader is told.
//
// Each case runs twice. On a wide screen the pickers open beside their pills and the start is a
// click on its button; on a narrow one they rise from the bottom and the start is its keys.
//
// - A step on an option, a model, a decision or a branch opens the picker that holds it, and so
//   does reading one: the closed screen shows an option only through its pill.
// - On a control that takes no input, as every one does while a start is in flight, a step does
//   what a person can: it presses it, and asserts nothing.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DaemonStub, onScreenOf, renderApp, type Sent, settle } from "./newRunApp";
import {
  REQUEST_FIELD,
  refusalOf,
  reportOf,
  requestOf,
  SCRIPT,
  type ScriptCase,
  type Step,
  type Verdict,
} from "./newRunScript";

interface Way {
  readonly name: string;
  readonly width: number;
  readonly startsBy: "button" | "keys";
}

const WAYS: Way[] = [
  { name: "a wide screen, with the button", width: 1440, startsBy: "button" },
  { name: "a narrow screen, with the keys", width: 390, startsBy: "keys" },
];

type PillName = "Workflow" | "Model" | "Decisions" | "Options";

/** Text `user.type` types as written: `{` and `[` open key names unless doubled. */
function typed(text: string): string {
  return text.replaceAll("{", "{{").replaceAll("[", "[[");
}

function wordsOf(element: Element | null | undefined): string {
  return (element?.textContent ?? "").replace(/\s+/g, " ").trim();
}

/** The words of an exact accessible name, whatever a pattern would read in them. */
function named(label: string): RegExp {
  return new RegExp(`^${label.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\b`);
}

class Driver {
  readonly user = userEvent.setup({ delay: null });
  readonly daemon = new DaemonStub();
  /** The requests no `*_sent` step took yet, oldest first. */
  private taken = 0;

  constructor(readonly way: Way) {}

  // What is on screen.

  startButton(): HTMLButtonElement {
    // A sheet hides the page under it from a screen reader, and the start with it.
    const button = screen.getByRole<HTMLButtonElement>("button", {
      name: /^(Start run|Starting)/,
      hidden: true,
    });
    expect(button.disabled, "the start leaves the Tab order").toBe(false);
    return button;
  }

  isStarting(): boolean {
    return this.startButton().getAttribute("aria-disabled") === "true";
  }

  pills(): HTMLElement[] {
    return screen.queryAllByRole("button", {
      name: /^(Workflow|Model|Decisions|Options): /,
      hidden: true,
    });
  }

  picker(): HTMLElement | null {
    return screen.queryByRole("dialog");
  }

  notice(): HTMLElement | null {
    const [notice] = screen
      .queryAllByRole("alert")
      .flatMap((alert) => [...alert.querySelectorAll<HTMLElement>(".start-notice")]);
    return notice ?? null;
  }

  /** The control that holds `field`, on the box or in the picker of options. */
  async field(field: string): Promise<HTMLElement> {
    if (field === REQUEST_FIELD) return this.text() ?? this.missing(field);
    return (
      this.input(field) ??
      ((await this.open("Options")) ? this.input(field) : null) ??
      this.missing(field)
    );
  }

  private missing(field: string): never {
    throw new Error(`the screen shows no \`${field}\``);
  }

  text(): HTMLElement | null {
    const labels = ["Request", "Note for the agents", "Run name"];
    const found = labels.map((name) => screen.queryByRole("textbox", { name, hidden: true }));
    return found.find((box) => box !== null) ?? null;
  }

  /** The control of a declared input, read out by its name or, a checkbox, by what it does. */
  private input(name: string): HTMLElement | null {
    const declared = SCRIPT.workflows
      .flatMap(({ listed }) => listed.inputs ?? [])
      .find((input) => input.name === name);
    const controls = [name, declared?.description ?? name].map((label) =>
      screen.queryByLabelText(label, { selector: "input, textarea, select" }),
    );
    return controls.find((control) => control !== null) ?? null;
  }

  shows(control: HTMLElement): string {
    if (control instanceof HTMLInputElement && control.type === "checkbox") {
      return String(control.checked);
    }
    return (control as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement).value;
  }

  /** What is wrong with `field`, as a screen reader is told it. */
  says(control: HTMLElement): string | null {
    const id = control.getAttribute("aria-errormessage");
    if (!id) {
      expect(control.getAttribute("aria-invalid"), "invalid with no words").not.toBe("true");
      return null;
    }
    expect(control.getAttribute("aria-invalid")).toBe("true");
    expect(control.getAttribute("aria-describedby")).toBe(id);
    return wordsOf(document.getElementById(id));
  }

  // What the person does.

  async close() {
    if (!this.picker()) return;
    await this.user.keyboard("{Escape}");
    await settle();
    expect(this.picker(), "Escape closes the picker").toBeNull();
  }

  /** Opens the picker of a pill, unless it is open or cannot be. */
  async open(pill: PillName): Promise<HTMLElement | null> {
    return this.openFrom(() =>
      this.pills().find((candidate) => candidate.ariaLabel?.startsWith(`${pill}: `)),
    );
  }

  private async openFrom(find: () => HTMLElement | undefined): Promise<HTMLElement | null> {
    if (find()?.getAttribute("aria-expanded") !== "true") {
      await this.close();
      const opener = find();
      if (!opener) throw new Error("nothing on screen opens it");
      await this.user.click(opener);
      await settle();
    }
    expect(this.picker() === null, "a start in flight opens nothing").toBe(this.isStarting());
    return this.picker();
  }

  async start() {
    if (this.way.startsBy === "keys") {
      await this.user.keyboard("{Meta>}{Enter}{/Meta}");
    } else {
      await this.user.click(this.startButton());
    }
  }

  async type(field: string, text: string) {
    if (field === REQUEST_FIELD) {
      await this.close();
      const offer = screen.queryByRole("button", { name: /^(Add a note|Name this run)/ });
      if (offer) await this.user.click(offer);
    }
    const control = await this.field(field);
    const free = !(control as HTMLInputElement).readOnly;
    if (document.activeElement !== control) await this.user.click(control);
    // user-event refuses to clear a field that takes no text; a person's keys go nowhere.
    if (free) await this.user.clear(control);
    if (text) await this.user.type(control, typed(text), { skipClick: true });
    if (free) {
      expect(document.activeElement, `\`${field}\` keeps the focus`).toBe(control);
      expect(this.shows(control)).toBe(text);
    }
  }

  async choose(field: string, value: string) {
    const control = await this.field(field);
    if (control instanceof HTMLSelectElement) await this.user.selectOptions(control, value);
    else await this.user.click(control);
    await settle();
    expect(this.shows(await this.field(field)), `one action chooses \`${value}\``).toBe(value);
  }

  async pickWorkflow(name: string) {
    const picker = await this.open("Workflow");
    if (picker) await this.user.click(within(picker).getByRole("option", { name: named(name) }));
  }

  async pickModel(path: string | null, runner: string | null) {
    const picker = await this.open("Model");
    if (!picker) return;
    const only = within(picker).queryByRole("radiogroup");
    if (only) {
      const model = SCRIPT.models.find((candidate) => candidate.name === runner);
      const label = [model?.model, model?.effort].filter(Boolean).join(" · ");
      await this.user.click(within(only).getByRole("radio", { name: named(label) }));
      return;
    }
    const list = within(picker).getByRole("combobox", { name: `Model for ${path ?? "all steps"}` });
    await this.user.selectOptions(list, runner ?? "");
  }

  async decide(gate: string, answer: string | null) {
    const picker = await this.open("Decisions");
    if (!picker) return;
    const early = SCRIPT.workflows
      .flatMap(({ outline }) => outline.decisions ?? [])
      .find((decision) => decision.gate === gate);
    const list = within(picker).getByRole("combobox", { name: early?.question ?? gate });
    await this.user.selectOptions(list, answer ?? "");
  }

  async askAtEveryGate(on: boolean) {
    const picker = await this.open("Decisions");
    if (!picker) return;
    const name = on ? /^Ask at every gate/ : /^Ask when needed/;
    await this.user.click(within(picker).getByRole("radio", { name }));
  }

  /** The picker the branch in the title opens. */
  private startFrom(): Promise<HTMLElement | null> {
    return this.openFrom(() => {
      const title = screen.getByRole("heading", { level: 1, hidden: true });
      return within(title).getAllByRole("button", { hidden: true }).at(-1);
    });
  }

  // What the daemon answers.

  private answered(method: Sent["method"], back: number): Sent {
    const sent = this.daemon.sentTo(method).at(-back);
    if (!sent) throw new Error(`no ${method} to answer`);
    return sent;
  }

  private report(back: number, verdict: Verdict) {
    const { params, resolve } = this.answered("run.preflight", back);
    resolve(reportOf(params, "readiness", verdict));
  }

  // What the daemon received.

  private take(method: Sent["method"], extra: object, step: Step) {
    const { step: _step, ...sent } = step as Extract<Step, { step: "start_sent" }>;
    const next = this.daemon.sent[this.taken];
    this.taken += 1;
    expect({ method: next?.method, params: next?.params }).toEqual({
      method,
      params: { ...requestOf(sent), ...extra },
    });
  }

  untaken(): Sent[] {
    return this.daemon.sent.slice(this.taken);
  }

  async run(step: Step) {
    switch (step.step) {
      case "open":
      case "come_back":
        await this.user.click(screen.getByRole("link", { name: "Open New run" }));
        break;
      case "leave":
        await this.close();
        await this.user.click(screen.getByRole("link", { name: "Go elsewhere" }));
        break;
      case "type":
        await this.type(step.field, step.text);
        break;
      case "leave_field": {
        const control = await this.field(step.field);
        expect(document.activeElement, `not typing into \`${step.field}\``).toBe(control);
        await this.user.tab();
        expect(document.activeElement, "Tab stays in it").not.toBe(control);
        break;
      }
      case "choose":
        await this.choose(step.field, step.value);
        break;
      case "pick_workflow":
        await this.pickWorkflow(step.workflow);
        break;
      case "pick_model":
        await this.pickModel(step.path ?? null, step.runner ?? null);
        break;
      case "decide":
        await this.decide(step.gate, step.answer ?? null);
        break;
      case "ask_at_every_gate":
        await this.askAtEveryGate(step.on);
        break;
      case "start_from": {
        const picker = await this.startFrom();
        const branch = { name: named(step.branch) };
        if (picker) await this.user.click(within(picker).getByRole("radio", branch));
        break;
      }
      case "include_uncommitted": {
        const picker = await this.startFrom();
        const box = picker && within(picker).getByRole<HTMLInputElement>("checkbox");
        if (box) {
          expect(box.checked).toBe(!step.on);
          await this.user.click(box);
        }
        break;
      }
      case "pick_recent": {
        const row = screen.getByRole("button", { name: named(step.request) });
        await this.user.click(row);
        break;
      }
      case "start":
        await this.start();
        break;
      case "take_way_out":
        await this.user.click(screen.getByRole("button", { name: step.label }));
        break;
      case "report":
        this.report(1, step);
        break;
      case "late_report":
        this.report(2, step);
        break;
      case "refuse_start": {
        const { params, reject } = this.answered("run.start", 1);
        reject(refusalOf(params, step));
        break;
      }
      case "run_started": {
        const { params, resolve } = this.answered("run.start", 1);
        resolve({ id: "01JSCRIPTRUN000000000000001", workflow: params.workflow, revision: 1 });
        await settle();
        expect(screen.getByText("/runs/$runId"), "the run's page opens").toBeTruthy();
        break;
      }
      case "preflight_sent":
        this.take("run.preflight", { mode: "readiness" }, step);
        break;
      case "start_sent":
        this.take("run.start", { return_after_commit: true }, step);
        break;
      case "nothing_sent":
        expect(this.untaken()).toEqual([]);
        break;
      case "field_shows":
        expect(this.shows(await this.field(step.field))).toBe(step.text);
        break;
      case "field_says":
        expect(this.says(await this.field(step.field))).toBe(step.words ?? null);
        break;
      case "field_focused":
        expect(document.activeElement).toBe(await this.field(step.field));
        break;
      case "way_out_focused":
        expect(document.activeElement).toBe(screen.getByRole("button", { name: step.label }));
        break;
      case "text_reads_as": {
        const { labels } = (this.text() ?? {}) as Partial<HTMLTextAreaElement>;
        expect(labels ? wordsOf(labels[0]) : null).toBe(step.label ?? null);
        break;
      }
      case "box_says":
        expect(screen.getByText(step.words)).toBeTruthy();
        break;
      case "title_says":
        expect(wordsOf(screen.getByRole("heading", { level: 1, hidden: true }))).toBe(step.words);
        break;
      case "pills_show":
        expect(
          this.pills().map((pill) => {
            const label = wordsOf(pill);
            const [name] = (pill.ariaLabel ?? "").split(`: ${label}`);
            return { name, label, state: pill.dataset.pill };
          }),
        ).toEqual(step.pills);
        break;
      case "summary_says":
        expect(screen.getByText(step.words)).toBeTruthy();
        break;
      case "stops_show": {
        const stops = within(screen.getByRole("list", { name: "Steps" })).getAllByRole("listitem");
        expect(stops.map((stop) => wordsOf(stop.querySelector("span")))).toEqual(step.stops);
        break;
      }
      case "warnings_show": {
        const warnings = [...document.querySelectorAll(".run-warning")].map(wordsOf);
        expect(warnings).toEqual(step.words);
        break;
      }
      case "notice_says": {
        const says = [...(this.notice()?.querySelectorAll("p") ?? [])].map(wordsOf).join(" ");
        expect(says || null).toBe(step.words?.replaceAll("`", "") ?? null);
        break;
      }
      case "ways_out": {
        const ways = [...(this.notice()?.querySelectorAll("button") ?? [])];
        expect(ways.map((way) => way.ariaLabel ?? wordsOf(way))).toEqual(step.labels);
        break;
      }
      case "recents_show": {
        const recent = screen.queryByRole("region", { name: "Start from a recent run" });
        const rows = recent ? within(recent).getAllByRole("button") : [];
        expect(
          rows.map((row) => {
            const [request, workflow] = [...row.children].map(wordsOf);
            return { request, workflow };
          }),
        ).toEqual(step.runs);
        break;
      }
      case "start_says":
        expect(this.startButton().ariaLabel).toBe(step.words);
        break;
      case "screen_open":
        expect(screen.queryByRole("main") !== null).toBe(step.open);
        break;
      default: {
        const unknown: never = step;
        throw new Error(`no step ${JSON.stringify(unknown)}`);
      }
    }
    await settle();
  }
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function run(way: Way, scriptCase: ScriptCase) {
  onScreenOf(way.width);
  const driver = new Driver(way);
  renderApp();
  await settle();
  for (const [index, step] of scriptCase.steps.entries()) {
    try {
      await driver.run(step);
    } catch (failure) {
      if (failure instanceof Error) {
        failure.message = `step ${index + 1} ${JSON.stringify(step)}: ${failure.message}`;
      }
      throw failure;
    }
  }
  expect(driver.untaken(), "the case ends with requests it does not state").toEqual([]);
  expect(driver.daemon.unanswered, "the screen asked what no step answers").toEqual([]);
}

describe.each(WAYS)("the New run screen runs the script on $name", (way) => {
  it.each(SCRIPT.cases.map((scriptCase) => [scriptCase.name, scriptCase] as const))(
    "%s",
    (_name, scriptCase) => run(way, scriptCase),
  );
});
