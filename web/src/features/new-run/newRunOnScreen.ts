// Runs the New run script on the rendered screen, for the two suites that do: each case on a fresh
// app, each person step as the clicks and keys a person makes, each daemon step as the answer to
// the request the screen sent, and each observation read from what the page shows and what a screen
// reader is told.
//
// On a wide screen the pickers open beside their pills and the start is a click on its button; on
// a narrow one they rise from the bottom and the start is its keys.
//
// - A step on an option, a decision or a branch opens the picker that holds it, and so does
//   reading one: the closed screen shows an option only through its pill.
// - On a control that takes no input, as every one does while a start is in flight, a step does
//   what a person can: it presses it, and asserts nothing.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { formatWhen } from "../../lib/format";
import { onScreenOf, settle } from "../../lib/onScreen";
import type { Measure, RunView } from "../../protocol/generated";
import {
  asRead,
  atTheMoment,
  listOnScreen,
  openPicker,
  runInPicker,
  ScriptedLists,
  wordsOf,
} from "../models/pickerOnScreen";
import { bare, runSteps } from "../models/pickerScript";
import { IT_RESETS, LIMIT_FOR_THIS_RUN } from "./limit";
import { ALL_STEPS, BACK_TO_DEFAULTS, CHOOSE_BY_STEP } from "./newRun";
import { DaemonStub, renderApp, type Sent } from "./newRunApp";
import {
  LIMIT_FIELDS,
  REQUEST_FIELD,
  refusalOf,
  reportOf,
  requestOf,
  SCRIPT,
  type ScriptCase,
  type Step,
  scriptLists,
  type Verdict,
} from "./newRunScript";

interface Way {
  readonly name: string;
  readonly width: number;
  readonly startsBy: "button" | "keys";
}

export const WIDE: Way = {
  name: "a wide screen, with the button",
  width: 1440,
  startsBy: "button",
};

export const NARROW: Way = { name: "a narrow screen, with the keys", width: 390, startsBy: "keys" };

type PillName = "Workflow" | "Model" | "Decisions" | "Limit" | "Options";

/** The control that starts the run. A sheet hides it, with the page under it, from a screen reader. */
const START = { name: /^(Start run|Starting)/, hidden: true };

/** Text `user.type` types as written: `{` and `[` open key names unless doubled. */
function typed(text: string): string {
  return text.replaceAll("{", "{{").replaceAll("[", "[[");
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
  private readonly lists: ScriptedLists;

  constructor(
    readonly way: Way,
    { lists }: ScriptCase,
  ) {
    this.lists = new ScriptedLists(lists?.by_step, (changes) => scriptLists(lists, changes));
    this.daemon.answers["provider.models"] = this.lists.call;
  }

  // What is on screen.

  /** Whether New run is on screen, and not the page of the run it became. */
  isOpen(): boolean {
    return screen.queryByRole("button", START) !== null;
  }

  startButton(): HTMLButtonElement {
    const button = screen.getByRole<HTMLButtonElement>("button", START);
    expect(button.disabled, "the start leaves the Tab order").toBe(false);
    return button;
  }

  isStarting(): boolean {
    return this.startButton().getAttribute("aria-disabled") === "true";
  }

  pills(): HTMLElement[] {
    return screen.queryAllByRole("button", {
      name: /^((Workflow|Model|Decisions|Limit|Options): |Limit$)/,
      hidden: true,
    });
  }

  notice(): HTMLElement | null {
    const [notice] = screen
      .queryAllByRole("alert")
      .flatMap((alert) => [...alert.querySelectorAll<HTMLElement>(".start-notice")]);
    return notice ?? null;
  }

  /** The control that holds `field`, on the box or in the picker of the limit or of options. */
  async field(field: string): Promise<HTMLElement> {
    if (field === REQUEST_FIELD) return this.text() ?? this.missing(field);
    const measure = LIMIT_FIELDS[field];
    if (measure) {
      const picker = await this.open("Limit");
      return picker ? this.limitField(picker, measure) : this.missing(field);
    }
    return (
      this.input(field) ??
      ((await this.open("Options")) ? this.input(field) : null) ??
      this.missing(field)
    );
  }

  private limitField(picker: HTMLElement, measure: Measure): HTMLElement {
    const name = { cost: "Cost", tokens: "Tokens" }[measure];
    return within(picker).getByRole("textbox", { name });
  }

  /** Who set the limit of `measure`, which a reader hears with its field. */
  private limitSetBy(picker: HTMLElement, measure: Measure): string | null {
    const field = this.limitField(picker, measure);
    if (field.getAttribute("aria-invalid") === "true") return null;
    const describedBy = field.getAttribute("aria-describedby");
    return describedBy ? wordsOf(document.getElementById(describedBy)) : null;
  }

  /** The line of the past runs, while the picker of the limit is open. */
  private pastRuns() {
    const line = openPicker()?.querySelector(".limit-past");
    if (!line) return null;
    const saidOf = (mark: Element) => mark.getAttribute("title");
    return {
      says: wordsOf(line.querySelector("figcaption")),
      runs: [...line.querySelectorAll(".past-axis > i")].map(saidOf),
      limit: [...line.querySelectorAll(".past-limit")].map(saidOf),
      reader: within(line as HTMLElement).getByRole("img").ariaLabel,
    };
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
    if (!openPicker()) return;
    if (this.goesBack()) await this.back();
    await this.user.keyboard("{Escape}");
    await settle();
    expect(openPicker(), "Escape closes the picker").toBeNull();
  }

  // The picker of models.

  models(): HTMLElement {
    const picker = openPicker();
    if (!picker?.matches("[aria-label=Model], [aria-label=Models]")) {
      throw new Error("the picker of models is closed");
    }
    return picker;
  }

  /** The way back from the models of a row, when there is one. */
  private goesBack(): HTMLElement | null {
    return screen.queryByRole("button", { name: "Back to every step" });
  }

  private async back() {
    const left = wordsOf(this.models().querySelector(".picker-back h2"));
    if (this.way.startsBy === "button") await this.user.keyboard("{Escape}");
    else await this.user.click(this.goesBack() ?? this.missing("way back"));
    expect(document.activeElement, "the focus is on the row they left").toBe(this.stepRow(left));
  }

  private async closeModels() {
    const sheet = within(this.models()).queryByRole("button", { name: "Done" });
    expect(sheet !== null, "a sheet says how to close it").toBe(this.way.startsBy === "keys");
    if (sheet) await this.user.click(sheet);
    else await this.close();
    expect(document.activeElement, "the focus is back on the pill").toBe(this.modelPill());
  }

  private modelPill(): HTMLElement | undefined {
    return this.pills().find((pill) => pill.ariaLabel?.startsWith("Model: "));
  }

  private stepRow(label: string): HTMLElement {
    const rows = [...this.models().querySelectorAll<HTMLElement>(".step-row")];
    return rows.find((row) => row.dataset.steps === label) ?? this.missing(label);
  }

  /** What each row of steps says, `ALL_STEPS` first when it is there. */
  private stepRows() {
    return [...this.models().querySelectorAll<HTMLElement>(".step-row")].map((row) => {
      const [steps, model] = [row.querySelector("span"), row.querySelector("b")].map(wordsOf);
      expect(row.ariaLabel?.startsWith(`${steps}: `), "a reader hears its steps").toBe(true);
      const { changed } = row.dataset;
      return { steps, model, changed: changed === "true", stop: wordsOf(row.querySelector("em")) };
    });
  }

  /** Opens the picker of a pill, unless it is open or cannot be. */
  async open(pill: PillName): Promise<HTMLElement | null> {
    return this.openFrom(() =>
      this.pills().find((candidate) => candidate.ariaLabel?.split(": ")[0] === pill),
    );
  }

  private async openFrom(find: () => HTMLElement | undefined): Promise<HTMLElement | null> {
    if (find()?.getAttribute("aria-expanded") !== "true") {
      const asked = this.daemon.sent.length;
      await this.close();
      const opener = find();
      if (!opener) throw new Error("nothing on screen opens it");
      await this.user.click(opener);
      await settle();
      this.passOver(asked);
    }
    expect(openPicker() === null, "a start in flight opens nothing").toBe(this.isStarting());
    return openPicker();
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
    const wasOpen = openPicker() !== null;
    const control = await this.field(field);
    const free = !(control as HTMLInputElement).readOnly;
    // A limit that opens on an amount has it selected, so the first key takes its place.
    const writesOver = field in LIMIT_FIELDS && !wasOpen && document.activeElement === control;
    if (document.activeElement !== control) await this.user.click(control);
    // user-event refuses to clear a field that takes no text; a person's keys go nowhere.
    if (free && !(writesOver && text)) await this.user.clear(control);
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

  /**
   * Takes the question a person asks on the way to a picker, which no step states: a screen takes
   * them out of the field they type in, and closes the picker they pick a model in, before it opens
   * another. There were `asked` requests before.
   */
  private passOver(asked: number) {
    const onTheWay = this.daemon.sent.splice(asked);
    expect(onTheWay.map(({ method }) => method)).toEqual(
      onTheWay.length > 0 ? ["run.preflight"] : [],
    );
  }

  nothingLeft() {
    expect(this.daemon.sent.slice(this.taken)).toEqual([]);
    this.lists.nothingLeft();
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
      case "open_models":
        await this.open("Model");
        break;
      case "close_models":
        await this.closeModels();
        break;
      case "enter_models":
        await this.user.click(this.stepRow(step.row));
        break;
      case "back_to_steps":
        await this.back();
        break;
      case "choose_by_step":
        await this.user.click(screen.getByRole("button", { name: CHOOSE_BY_STEP }));
        break;
      case "back_to_defaults":
        await this.user.click(screen.getByRole("button", { name: BACK_TO_DEFAULTS }));
        break;
      case "open_limit":
        expect((await this.open("Limit"))?.ariaLabel).toBe(LIMIT_FOR_THIS_RUN);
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
        const { warnings = [], says = [] } = step;
        const [before] = SCRIPT.recent_runs;
        if (!before) throw new Error("the script has no run to start one like");
        const run: RunView = {
          ...before,
          id: "01JSCRIPTRUN000000000000001",
          workflow: params.workflow,
          revision: 1,
          status: "running",
        };
        this.daemon.runs(run);
        resolve({ ...run, warnings });
        await settle();
        expect(screen.getByRole("region", { name: "Thread" }), "its window opens").toBeTruthy();
        const told = [...document.querySelectorAll(".run-done .run-line")].map(wordsOf);
        expect(told).toEqual(says.map(asRead));
        break;
      }
      case "preflight_sent":
        this.take("run.preflight", { mode: "readiness" }, step);
        break;
      case "start_sent":
        this.take(
          "run.start",
          { return_after_commit: true, idempotency_key: expect.any(String) },
          step,
        );
        break;
      case "models_listed":
      case "models_asked":
        this.lists.take(step);
        break;
      case "nothing_sent":
        this.nothingLeft();
        break;
      case "field_shows":
        expect(this.shows(await this.field(step.field))).toBe(step.text);
        break;
      case "field_says":
        expect(asRead(this.says(await this.field(step.field)))).toBe(asRead(step.words));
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
            const [name] = (pill.ariaLabel ?? "").split(": ");
            return { name, label: wordsOf(pill), state: pill.dataset.pill };
          }),
        ).toEqual(step.pills);
        break;
      case "model_pill_shows": {
        const { step: _step, provider: _inTheMark, ...stated } = step;
        const pill = this.modelPill() ?? this.missing("model pill");
        const marks = [...pill.querySelectorAll<SVGElement>(".provider-mark")];
        // A problem takes the place of the marks.
        const problem = stated.state === "problem" ? { marks: [] } : {};
        const shown = {
          label: wordsOf(pill),
          marks: marks.map((mark) => mark.dataset.cli).filter(Boolean),
          spoken: pill.ariaLabel,
          state: pill.dataset.pill,
        };
        expect(bare(shown)).toEqual(bare({ ...stated, ...problem }));
        break;
      }
      case "limit_reads":
        expect(this.pills().map((pill) => pill.ariaLabel)).toContain(step.spoken);
        break;
      case "limit_set_by": {
        const picker = (await this.open("Limit")) ?? this.missing("limit");
        expect(this.limitSetBy(picker, "cost")).toBe(step.cost ?? null);
        expect(this.limitSetBy(picker, "tokens")).toBe(step.tokens ?? null);
        break;
      }
      case "past_runs_show": {
        const { past } = step;
        const stated = past && {
          says: past.says,
          runs: past.runs.map(({ says }) => says),
          limit: past.limit ? [past.limit.says] : [],
          reader: past.reader,
        };
        expect(this.pastRuns()).toEqual(stated ?? null);
        break;
      }
      case "low_plans_show": {
        const said = [...document.querySelectorAll(".low-plans > p")].map(wordsOf);
        const plans = (step.plans ?? []).map(({ says, resets_at }) =>
          resets_at === undefined
            ? says
            : `${says} ${IT_RESETS} ${formatWhen(resets_at, SCRIPT.now)}.`,
        );
        expect(said).toEqual([...plans, ...(step.text ? [step.text] : [])]);
        break;
      }
      case "models_open":
        expect(openPicker() !== null).toBe(step.open);
        break;
      case "step_models_show": {
        const { step: _step, ...stated } = step;
        const picker = this.models();
        const rows = this.stepRows();
        const all = rows.find(({ steps }) => steps === ALL_STEPS);
        const shown = {
          all: all?.model,
          rows: rows.filter((row) => row !== all),
          keep: wordsOf(picker.querySelector(".step-keep")),
          back_to_defaults:
            within(picker).queryByRole("button", { name: BACK_TO_DEFAULTS }) !== null,
        };
        const read = stated.rows.map((row) => ({ ...row, stop: asRead(row.stop) }));
        expect(bare(shown)).toEqual(bare({ ...stated, rows: read }));
        break;
      }
      case "models_show": {
        const { step: _step, ...stated } = step;
        const picker = this.models();
        const heading = wordsOf(picker.querySelector(".picker-back h2"));
        const by_step = within(picker).queryByRole("button", { name: CHOOSE_BY_STEP }) !== null;
        const shown = {
          title: heading || picker.ariaLabel,
          goes_back: this.goesBack() !== null,
          by_step,
          ...listOnScreen(picker),
        };
        expect(bare(shown)).toEqual(bare(stated));
        break;
      }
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
        expect(says || null).toBe(asRead(step.words) ?? null);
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
        expect(this.isOpen()).toBe(step.open);
        break;
      default:
        await runInPicker(this.user, step);
        if (step.step === "enter_in_search") expect(openPicker(), "Enter is done").toBeNull();
    }
    await settle();
  }
}

async function run(way: Way, scriptCase: ScriptCase) {
  onScreenOf(way.width);
  const driver = new Driver(way, scriptCase);
  renderApp();
  await settle();
  await runSteps(scriptCase.steps, (step) => driver.run(step));
  driver.nothingLeft();
  expect(driver.daemon.unanswered, "the screen asked what no step answers").toEqual([]);
}

/** Every case of the script, on a screen of this way. */
export function runScriptOn(way: Way) {
  atTheMoment(SCRIPT.now);

  describe(`the New run screen runs the script on ${way.name}`, () => {
    it.each(SCRIPT.cases.map((scriptCase) => [scriptCase.name, scriptCase] as const))(
      "%s",
      (_name, scriptCase) => run(way, scriptCase),
    );
  });
}
