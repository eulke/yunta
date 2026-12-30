// Runs every case of the New run script on the bare `NewRun`, through what the screen reads and
// calls and nothing else, so a rule that fails here is the model's and not the screen's.
//
// A person step first finds what it takes in what the model offers, the way a person finds it on
// a screen, and a case no person could take fails.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { QueryClient } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import type { ProjectChoice } from "../../components/projectChoices";
import { YuntaWebClient, yuntaClient } from "../../protocol/client";
import type {
  ExecutionFallback,
  PreflightReport,
  Refresh,
  RunRequest,
  RunView,
} from "../../protocol/generated";
import { shownRows } from "../models/modelPicker";
import {
  actionOf,
  bare,
  type CaseLists,
  type ListChange,
  type PersonStep,
  pickedRows,
  runSteps,
  shownDock,
  shownSection,
} from "../models/pickerScript";
import { Draft } from "./draft";
import type { LimitPicker, OnLine } from "./limit";
import {
  type Action,
  type Call,
  type Field,
  type FieldView,
  type Focus,
  type ModelsAction,
  NewRun,
  PILL_NAMES,
  projectLabel,
  projectsToPick,
  type Question,
  type Reaction,
  type RowModels,
  type StepModels,
  type StepRow,
  TEXT,
  titleText,
  type WayOut,
  wayOutLabel,
} from "./newRun";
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
  scriptSummaries,
  scriptUsage,
  type Verdict,
} from "./newRunScript";

function fieldCalled(name: string): Field {
  const measure = LIMIT_FIELDS[name];
  if (measure) return { kind: "limit", measure };
  return name === REQUEST_FIELD ? TEXT : { kind: "input", name };
}

/** The model with the calls it asked for and the focus it gave, as a screen keeps them. */
class Screen {
  readonly model = NewRun.of({ project: SCRIPT.project.name, workspace: null });
  /** Not yet taken by a `*_sent` step, oldest first. */
  readonly sent: Call[] = [];
  /** Every `run.preflight`, oldest first. */
  readonly asked: { question: Question; run: RunRequest }[] = [];
  /** The `provider.models` no `models_asked` step took yet, oldest first. */
  readonly modelsAsked: Refresh[] = [];
  /** The newest one, until it is answered. */
  private listing: Refresh | null = null;
  starting: RunRequest | null = null;
  focus: Focus | null = null;

  constructor(private readonly lists: CaseLists = {}) {
    this.model.projectRead(SCRIPT.project);
    this.model.runsListed(SCRIPT.recent_runs);
    this.react(this.model.workflowsListed(scriptSummaries()));
  }

  act(action: Action) {
    this.react(this.model.act(action));
  }

  react({ send, focus }: Reaction) {
    this.focus = focus ?? this.focus;
    for (const call of send) {
      if (call.kind === "list_models") {
        this.listing = call.refresh;
        if (this.lists.by_step) {
          this.modelsAsked.push(call.refresh);
        } else {
          this.listModels();
        }
        continue;
      }
      if (call.kind === "read_usage") {
        const { workflow } = call.params;
        const usage = scriptUsage(workflow);
        if (usage) this.model.usageRead(workflow, usage);
        else this.model.usageUnread(workflow);
        continue;
      }
      this.sent.push(call);
      if (call.kind === "preflight") {
        this.asked.push({ question: call.question, run: call.params });
      } else {
        this.starting = call.params;
      }
    }
  }

  /** Answers the newest `provider.models`. */
  private listModels(changes?: Record<string, ListChange>) {
    const { listing } = this;
    if (listing === null) {
      throw new Error("no provider.models to answer");
    }
    this.listing = null;
    this.react(this.model.modelsListed(listing, scriptLists(this.lists, changes)));
  }

  take(step: Step) {
    switch (step.step) {
      case "open":
      case "come_back":
        return this.act({ kind: "open" });
      case "leave":
        return this.act({ kind: "leave" });
      case "type": {
        if (step.field === REQUEST_FIELD && this.model.textBox().kind === "offered") {
          this.act({ kind: "open_text" });
        }
        this.at(step.field);
        const field = fieldCalled(step.field);
        this.focus = { kind: "field", field };
        return this.act({ kind: "type", field, text: step.text });
      }
      case "leave_field":
        this.expectFocus(step.field);
        return this.act({ kind: "leave_field" });
      case "choose": {
        const { control } = this.input(step.field);
        const values =
          control.kind === "choice" ? control.choices.map((choice) => choice.value) : [];
        expect(control.kind === "checkbox" ? ["true", "false"] : values).toContain(step.value);
        return this.act({ kind: "choose", input: step.field, value: step.value });
      }
      case "pick_workflow": {
        const rows = this.model.workflowPicker("").flatMap((group) => group.rows);
        expect(rows.map((row) => row.name)).toContain(step.workflow);
        return this.act({ kind: "pick_workflow", workflow: step.workflow });
      }
      case "open_models":
        return this.models({ kind: "open" });
      case "close_models":
        return this.models({ kind: "close" });
      case "enter_models":
        return this.models({ kind: "enter", sessions: this.stepRow(step.row).sessions });
      case "back_to_steps":
        expect(this.row().goesBack, "there are rows to go back to").toBe(true);
        return this.models({ kind: "back" });
      case "choose_by_step":
        expect(this.row().byStep, "it is offered").toBe(true);
        return this.models({ kind: "choose_by_step" });
      case "back_to_defaults":
        expect(this.steps().backToDefaults, "it is offered").toBe(true);
        return this.models({ kind: "back_to_defaults" });
      case "open_limit":
        this.limit();
        return this.act({ kind: "open_limit" });
      case "decide": {
        const row = this.model.decisionPicker().early.find((early) => early.gate === step.gate);
        expect(row?.off, "the picker offers the gate").toBe(false);
        const answer = step.answer ?? null;
        if (answer !== null) {
          expect(row?.answers.map((offered) => offered.id)).toContain(answer);
        }
        return this.act({ kind: "decide", gate: step.gate, answer });
      }
      case "ask_at_every_gate":
        return this.act({ kind: "ask_at_every_gate", on: step.on });
      case "start_from": {
        const rows = this.model.startFromPicker()?.branches.map((row) => row.branch);
        expect(rows).toContain(step.branch);
        return this.act({ kind: "start_from", branch: step.branch });
      }
      case "include_uncommitted":
        expect(this.model.startFromPicker()?.uncommitted).toBeTruthy();
        return this.act({ kind: "include_uncommitted", on: step.on });
      case "pick_recent": {
        const run = this.model.recentRuns().find((recent) => recent.request === step.request);
        if (!run) {
          throw new Error("no recent run asked for it");
        }
        return this.act({ kind: "pick_recent", run });
      }
      case "start":
        return this.act({ kind: "start" });
      case "take_way_out": {
        const wayOut = this.waysOut().find((offered) => wayOutLabel(offered) === step.label);
        if (wayOut?.at !== "here") {
          throw new Error(`the model offers ${JSON.stringify(this.waysOut())}`);
        }
        return this.act({ kind: "take", remedy: wayOut.remedy });
      }
      case "report":
        return this.answer(-1, step);
      case "late_report":
        return this.answer(-2, step);
      case "refuse_start":
        return this.react(this.model.startFailed(refusalOf(this.takeStart(), step)));
      case "run_started":
        this.takeStart();
        expect(this.model.notShown(step.warnings ?? [])).toEqual(step.says ?? []);
        return this.model.started();
      case "preflight_sent":
      case "start_sent": {
        const { step: _step, ...sent } = step;
        const run = requestOf(sent);
        const call = this.sent.shift();
        if (step.step === "preflight_sent") {
          return expect(call).toEqual({
            kind: "preflight",
            question: expect.any(Number),
            params: { ...run, mode: "readiness" },
          });
        }
        expect(call).toEqual({
          kind: "start",
          params: { ...run, return_after_commit: true, idempotency_key: expect.any(String) },
        });
        if (call?.kind === "start") {
          expect(call.params.idempotency_key?.length).toBeGreaterThan(0);
        }
        return;
      }
      case "models_listed":
        return this.listModels(step.changes);
      case "models_asked":
        return expect(this.modelsAsked.shift()).toBe(step.refresh);
      case "nothing_sent":
        return this.nothingSent();
      case "field_shows":
        return expect(this.at(step.field).text).toBe(step.text);
      case "field_says":
        return expect(this.at(step.field).words).toBe(step.words ?? null);
      case "field_focused":
        return this.expectFocus(step.field);
      case "way_out_focused":
        return expect(this.focus?.kind === "way_out" && wayOutLabel(this.focus.wayOut)).toBe(
          step.label,
        );
      case "text_reads_as": {
        const text = this.model.textBox();
        return expect(text.kind === "shown" ? text.label : null).toBe(step.label ?? null);
      }
      case "box_says": {
        const text = this.model.textBox();
        const offered = text.kind === "offered" ? text.words : null;
        return expect([this.model.needsNothing(), offered]).toContain(step.words);
      }
      case "title_says":
        return expect(titleText(this.model.title())).toBe(step.words);
      case "pills_show":
        return expect(
          this.model
            .pills()
            .map(({ kind, label, state }) => ({ name: PILL_NAMES[kind], label, state })),
        ).toEqual(step.pills);
      case "model_pill_shows": {
        const { step: _step, provider: _inTheMark, ...stated } = step;
        const pill = this.model.pills().find((each) => each.kind === "model");
        const { label, marks, spoken, state } = pill ?? {};
        return expect(bare({ label, marks, spoken, state })).toEqual(bare(stated));
      }
      case "limit_reads": {
        const pill = this.model.pills().find((each) => each.kind === "limit");
        return expect(pill?.spoken).toBe(step.spoken);
      }
      case "limit_set_by": {
        const setBy = this.limit().fields.map((field) => [field.measure, field.setBy]);
        return expect(Object.fromEntries(setBy)).toEqual({
          cost: step.cost ?? null,
          tokens: step.tokens ?? null,
        });
      }
      case "past_runs_show": {
        const { past } = this.limit();
        const onLine = ({ amount, says }: OnLine) => ({ at: amount, says });
        const shown = past && {
          ...past,
          runs: past.runs.map(onLine),
          limit: past.limit && onLine(past.limit),
        };
        return expect(shown).toEqual(step.past ? { limit: null, ...step.past } : null);
      }
      case "low_plans_show": {
        const low = this.model.lowPlans(SCRIPT.now);
        const plans = low?.plans.map(({ says, resetsAt }) => ({ says, resets_at: resetsAt }));
        expect(bare({ plans })).toEqual(bare({ plans: step.plans }));
        return expect(low?.text ?? null).toBe(step.text ?? null);
      }
      case "models_open":
        return expect(this.model.modelPicker(SCRIPT.now) !== null).toBe(step.open);
      case "step_models_show": {
        const { step: _step, ...stated } = step;
        const { all, rows, keep, backToDefaults } = this.steps();
        const shown = {
          all: all?.reads,
          rows: rows.map(({ label, reads, changed, stop }) => ({
            steps: label,
            model: reads,
            changed,
            stop,
          })),
          keep,
          back_to_defaults: backToDefaults,
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "models_show": {
        const { step: _step, ...stated } = step;
        const { title, goesBack, byStep, models } = this.row();
        const shown = {
          title,
          goes_back: goesBack,
          by_step: byStep,
          sections: models.sections.map(shownSection),
          no_match: models.noMatch,
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "picked_model_is": {
        const picked = [{ provider: step.provider, model: step.model }];
        return expect(pickedRows(this.row().models.sections)).toEqual(picked);
      }
      case "dock_shows": {
        const { step: _step, ...stated } = step;
        return expect(shownDock(this.row().models.dock)).toEqual(bare(stated));
      }
      case "models_footer_says": {
        const picker = this.picker();
        const { scope, checked } = (picker.kind === "steps" ? picker : picker.models).footer;
        return expect({ scope, checked }).toEqual({ scope: step.scope, checked: step.checked });
      }
      case "summary_says":
        return expect(this.model.outline()?.summary).toBe(step.words);
      case "stops_show":
        return expect(this.model.outline()?.stops.map((stop) => stop.label)).toEqual(step.stops);
      case "warnings_show":
        return expect(this.model.warnings(SCRIPT.now)).toEqual(step.words);
      case "notice_says": {
        const said = this.model.notice()?.says.flatMap(({ lead, text }) => [lead, text]);
        return expect(said?.filter(Boolean).join(" ") ?? null).toBe(step.words ?? null);
      }
      case "ways_out":
        return expect(this.waysOut().map(wayOutLabel)).toEqual(step.labels);
      case "recents_show":
        return expect(this.model.recentRuns()).toEqual(step.runs);
      case "start_says":
        return expect(this.model.startLabel()).toBe(step.words);
      case "screen_open":
        return expect(this.model.isOpen()).toBe(step.open);
      default:
        this.inPicker(step);
        if (step.step === "enter_in_search") {
          this.models({ kind: "close" });
        }
    }
  }

  models(action: ModelsAction) {
    this.act({ kind: "models", action });
  }

  /** What a person does in the list of models on screen. */
  inPicker(step: PersonStep) {
    const { sections, dock } = this.row().models;
    this.models({ kind: "picker", action: actionOf(step, sections, dock) });
  }

  picker() {
    const picker = this.model.modelPicker(SCRIPT.now);
    if (!picker) {
      throw new Error("the model picker is closed");
    }
    return picker;
  }

  steps(): StepModels {
    const picker = this.picker();
    if (picker.kind !== "steps") {
      throw new Error(`the picker is on \`${picker.title}\``);
    }
    return picker;
  }

  row(): RowModels {
    const picker = this.picker();
    if (picker.kind !== "models") {
      throw new Error("the picker is on the steps");
    }
    return picker;
  }

  /** The row of the model picker that reads `label`. */
  stepRow(label: string): StepRow {
    const { all, rows } = this.steps();
    const row = [...(all ? [all] : []), ...rows].find((each) => each.label === label);
    if (!row) {
      throw new Error(`the picker has no row ${label}`);
    }
    return row;
  }

  nothingSent() {
    expect([this.sent, this.modelsAsked]).toEqual([[], []]);
  }

  answer(at: number, verdict: Verdict) {
    const asked = this.asked.at(at);
    if (!asked) {
      throw new Error("no run.preflight to answer");
    }
    this.react(this.model.checked(asked.question, reportOf(asked.run, "readiness", verdict)));
  }

  takeStart(): RunRequest {
    const run = this.starting;
    this.starting = null;
    if (!run) {
      throw new Error("no start is in flight");
    }
    return run;
  }

  waysOut(): ReadonlyArray<WayOut> {
    return this.model.notice()?.waysOut ?? [];
  }

  expectFocus(field: string) {
    expect(this.focus).toEqual({ kind: "field", field: fieldCalled(field) });
  }

  limit(): LimitPicker {
    const picker = this.model.limitPicker();
    if (!picker) {
      throw new Error("the model offers no limit");
    }
    return picker;
  }

  input(name: string): FieldView {
    const painted = [...this.model.fields(), ...this.model.options()];
    const field = painted.find((candidate) => candidate.input === name);
    if (!field) {
      throw new Error(`the model paints no \`${name}\``);
    }
    return field;
  }

  /** The text of a field and the words at it. */
  at(field: string): { text: string; words: string | null } {
    const measure = LIMIT_FIELDS[field];
    if (measure) {
      const view = this.limit().fields.find((each) => each.measure === measure);
      if (!view) {
        throw new Error(`the limit has no field for ${measure}`);
      }
      return view;
    }
    if (field !== REQUEST_FIELD) {
      return this.input(field);
    }
    const text = this.model.textBox();
    if (text.kind !== "shown") {
      throw new Error("the model paints no text");
    }
    return text;
  }
}

async function run(scriptCase: ScriptCase) {
  const screen = new Screen(scriptCase.lists);
  await runSteps(scriptCase.steps, (step) => screen.take(step));
  screen.nothingSent();
}

describe("the New run model runs the script", () => {
  it.each(SCRIPT.cases.map((scriptCase) => [scriptCase.name, scriptCase] as const))(
    "%s",
    (_name, scriptCase) => run(scriptCase),
  );
});

// What the script leaves to each screen: the projects, a run that follows another, a daemon that
// answers with an error, and lists that arrive late.

const STOPPED = {
  ...SCRIPT.recent_runs[0],
  id: "01J00000000000000000000009",
  workflow: "tidy",
  status: "stopped",
  request: " Round refunds ",
  base_sha: "abc1234",
} as RunView;

const FINISHED = {
  ...STOPPED,
  id: "01J00000000000000000000010",
  status: "finished",
  branch: "yunta/round-refunds",
} as RunView;

const TARGET = { project: SCRIPT.project.name, workspace: null };

function opened(model: NewRun): NewRun {
  model.projectRead(SCRIPT.project);
  model.workflowsListed(scriptSummaries());
  model.act({ kind: "open" });
  return model;
}

/** A correction the person is on, with the first check still unanswered. */
function correction(): NewRun {
  return opened(NewRun.following(TARGET, STOPPED, "key"));
}

/** The question or the start `reaction` asks for, if any. */
function sentBy({ send }: Reaction): Extract<Call, { kind: "preflight" | "start" }> | null {
  return send.find((call) => call.kind === "preflight" || call.kind === "start") ?? null;
}

function questionOf(reaction: Reaction): Extract<Call, { kind: "preflight" }> {
  const call = sentBy(reaction);
  if (call?.kind !== "preflight") {
    throw new Error(`expected a question, got ${JSON.stringify(reaction)}`);
  }
  return call;
}

const NO_COMMIT = {
  kind: { code: "base_ref_invalid" },
  message: "no such branch",
  fix: "Pick another branch.",
} as PreflightReport["issues"][number];

/**
 * Answers the question `reaction` asks with a report of the commit `baseSha` that finds nothing
 * wrong, or of a branch that names none.
 */
function answerTo(
  model: NewRun,
  reaction: Reaction,
  baseSha: string | null = "abc1234",
  target?: PreflightReport["target"],
): Reaction {
  const { question, params } = questionOf(reaction);
  return model.checked(question, {
    ...reportOf(params, "readiness", baseSha === null ? { issues: [NO_COMMIT] } : {}),
    base_sha: baseSha,
    target,
  });
}

/** The target of a run whose project is registered for `repository`. */
function targetIn(repository: string): NonNullable<RunView["target"]> {
  return {
    project_id: SCRIPT.project.name,
    repository_id: repository,
    changed_paths: [],
    dynamic_scope: false,
    writable_paths: [],
  };
}

describe("the project", () => {
  // The daemon calls the directory it was started in `default`: a name for a program.
  it.each([
    ["default", "/code/payments-api/", "payments-api"],
    ["payments", "/code/payments-api", "payments"],
    ["default", null, "default project"],
  ])("%s at %s is titled %s", (name, path, titled) => {
    const model = opened(NewRun.of(TARGET));
    model.projectRead({ ...SCRIPT.project, name, path });
    expect(model.title().project).toBe(titled);
  });

  it("is offered once for each directory", () => {
    const own = { name: null, path: "/code/api" };
    const api = { name: "api", path: "/code/api" };
    const web = { name: "web", path: "/code/web" };
    const offered = (listed: ProjectChoice[], inUse: string | null) =>
      projectsToPick(listed, inUse).map(({ name, path }) => [name, projectLabel(name, path)]);
    expect(offered([own, api, web], null)).toEqual([
      [null, "api"],
      ["web", "web"],
    ]);
    for (const inUse of ["api", "web"]) {
      expect(offered([own, api, web], inUse)).toEqual([
        ["api", "api"],
        ["web", "web"],
      ]);
    }
    expect(offered([own, web], "web")).toEqual([
      [null, "api"],
      ["web", "web"],
    ]);
    // Somebody who learns no path is offered them all.
    const unread = [own, api, web].map((project) => ({ ...project, path: null }));
    expect(offered(unread, "web")).toHaveLength(3);
  });
});

describe("a project with no workflow", () => {
  // A check names a workflow, so where there is none only the project can say nobody set it up.
  it.each([
    [
      false,
      "Repository is not initialized",
      "(missing `.yunta/config.yaml` and no starter workflows installed).",
      "Initialize project config",
    ],
    [true, "No workflows are available in this repository yet.", "", "Open Workflow Studio"],
  ])("with a configuration: %s", (has_config, lead, text, wayOut) => {
    const model = NewRun.of(TARGET);
    model.projectRead({ ...SCRIPT.project, has_config });
    model.workflowsListed([]);
    model.act({ kind: "open" });
    const { send, focus } = model.act({ kind: "start" });
    expect(send).toEqual([]);
    expect(focus?.kind).toBe("way_out");
    const notice = model.notice();
    expect(notice?.says).toEqual([{ lead, text }]);
    expect(notice?.waysOut.map(wayOutLabel)).toEqual([wayOut]);
  });
});

describe("a correction", () => {
  it("starts from the stopped run's request and holds its workflow", () => {
    const model = correction();
    expect(titleText(model.title())).toBe("Run a correction in payments-api from main");
    expect(model.title().note).toBe(
      "Commit the correction before starting. The stopped run stays as it is.",
    );
    expect(model.textBox()).toMatchObject({ text: "Round refunds" });
    expect(model.pills()[0]).toMatchObject({ kind: "workflow", label: "tidy", opens: false });
    model.act({ kind: "pick_workflow", workflow: "ship" });
    expect(model.workflow()).toBe("tidy");
    expect(model.recentRuns()).toEqual([]);
  });

  it("asks before it repeats the stopped run's own commit, and a start sent again keeps its key", () => {
    const model = correction();
    const withheld = answerTo(model, model.act({ kind: "start" }));
    expect(model.notice()?.says[0]?.lead).toBe("The commit has not changed.");
    expect(withheld).toEqual({
      send: [],
      focus: {
        kind: "way_out",
        wayOut: { at: "here", remedy: { kind: "repeat_commit" } },
      },
    });
    const start = model.act({ kind: "take", remedy: { kind: "repeat_commit" } });
    expect(model.notice()).toBeNull();
    expect(sentBy(start)?.kind).toBe("start");
    expect(sentBy(start)?.params).toMatchObject({ follows: STOPPED.id, idempotency_key: "key-0" });
    model.startFailed({ code: "unavailable", problem: "try again later" });
    const again = model.act({ kind: "take", remedy: { kind: "try_again" } });
    expect(sentBy(again)?.params).toEqual(sentBy(start)?.params);
  });

  // The project's branch can move between the question and the press, so what repeats a commit
  // names it. It is one more place to start from: the title says it, and a branch takes it back.
  it("repeats the stopped run's commit until a branch is picked", () => {
    const model = correction();
    answerTo(model, model.act({ kind: "start" }));
    const repeat = model.act({ kind: "take", remedy: { kind: "repeat_commit" } });
    expect(sentBy(repeat)?.params).toMatchObject({ base: STOPPED.base_sha });
    model.startFailed({ code: "unavailable", problem: "try again later" });
    const title = model.title();
    expect(titleText(title)).toBe("Run a correction in payments-api from the same commit");
    expect(title.fromChanged).toBe(true);
    model.act({ kind: "start_from", branch: "main" });
    const asks = model.act({ kind: "start" });
    expect(sentBy(answerTo(model, asks)), "it asks before it repeats it again").toBeNull();
    expect(model.notice()?.says[0]?.lead).toBe("The commit has not changed.");
  });

  // Only an answer says whether the fix is in the commit, and one from before the start may be old:
  // a correction that goes out without it can repeat the run that failed, step by step. The start
  // names the commit of that answer, since the branch can move before the daemon has it, and the
  // title goes on naming the branch.
  it("asks which commit it starts from before it goes out", () => {
    for (const answeredBefore of [false, true]) {
      const model = NewRun.following(TARGET, STOPPED, "key");
      model.projectRead(SCRIPT.project);
      model.workflowsListed(scriptSummaries());
      const opening = model.act({ kind: "open" });
      if (answeredBefore) {
        answerTo(model, opening);
        expect(model.notice(), "the fix is not in yet").not.toBeNull();
      }
      const asks = model.act({ kind: "start" });
      expect(sentBy(asks)?.kind).toBe("preflight");
      expect(model.isStarting()).toBe(true);
      expect(model.startLabel()).toBe("Starting…");
      const start = answerTo(model, asks, "def5678");
      expect(sentBy(start)?.params).toMatchObject({ follows: STOPPED.id, base: "def5678" });
      expect(model.notice()).toBeNull();
      model.startFailed({ code: "unavailable", problem: "try again later" });
      expect(titleText(model.title())).toBe("Run a correction in payments-api from main");
    }
  });

  // The fix is in what no commit has, so the run starts from another tree than the stopped one.
  it("starts from the same commit when it brings uncommitted changes", () => {
    const model = correction();
    answerTo(model, model.act({ kind: "take", remedy: { kind: "check_again" } }));
    expect(model.notice()).not.toBeNull();
    model.act({ kind: "include_uncommitted", on: true });
    expect(model.notice()).toBeNull();
    const start = model.act({ kind: "start" });
    expect(sentBy(start)?.kind).toBe("start");
    expect(sentBy(start)?.params).toMatchObject({ with_changes: true });
  });

  it("says why it could not learn its commit, and can be sent again", () => {
    const model = correction();
    const asks = model.act({ kind: "start" });
    const failed = model.checkFailed(questionOf(asks).question, {
      code: "unavailable",
      problem: "the daemon is shutting down",
    });
    expect(model.notice()?.says).toEqual([{ lead: "The daemon is shutting down.", text: "" }]);
    const wayOut: WayOut = { at: "here", remedy: { kind: "try_again" } };
    expect(failed).toEqual({ send: [], focus: { kind: "way_out", wayOut } });
    const again = model.act({ kind: "take", remedy: { kind: "try_again" } });
    expect(sentBy(answerTo(model, again, "def5678"))?.kind).toBe("start");
  });

  // A person who leaves meanwhile finds the run started, or the words that stopped it.
  it("goes on to start after the person leaves", () => {
    for (const [commit, starts] of [
      ["def5678", true],
      ["abc1234", false],
    ] as const) {
      const model = correction();
      const asks = model.act({ kind: "start" });
      model.act({ kind: "leave" });
      expect(sentBy(answerTo(model, asks, commit))?.kind === "start").toBe(starts);
      model.act({ kind: "open" });
      expect(model.notice() === null).toBe(starts);
    }
  });

  // The daemon refuses such a correction, in words that name no way back to it. The screen says it
  // before anybody starts one.
  it("does not start in another repository than the one the stopped run worked in", () => {
    const stopped = { ...STOPPED, target: targetIn("shop-payments") };
    const model = NewRun.following(TARGET, stopped, "key");
    model.workflowsListed(scriptSummaries());
    answerTo(model, model.act({ kind: "open" }), "def5678", targetIn("shop-storefront"));
    const checkAgain: WayOut = { at: "here", remedy: { kind: "check_again" } };
    expect(model.notice()).toEqual({
      says: [
        {
          lead: "This project is not the repository of the stopped run.",
          text: "Register that repository again, then check again.",
        },
      ],
      waysOut: [checkAgain],
    });
    const elsewhere = model.act({ kind: "start" });
    expect(answerTo(model, elsewhere, "def5678", targetIn("shop-storefront"))).toEqual({
      send: [],
      focus: { kind: "way_out", wayOut: checkAgain },
    });
    const back = model.act({ kind: "start" });
    const start = answerTo(model, back, "def5678", targetIn("shop-payments"));
    expect(model.notice()).toBeNull();
    expect(sentBy(start)?.kind).toBe("start");
  });
});

describe("a run that follows another one", () => {
  /** The run whose change the earlier one started from. */
  const FIRST = "01JX4VQ8R1NTZQ7B9M3H5K2C9X";
  const AFTER_FIRST = { run: FIRST, includes: FIRST };

  /** The screen that follows `earlier`, with the question it opens with. */
  function following(earlier: RunView): [NewRun, Reaction] {
    const model = NewRun.following(TARGET, earlier, "key");
    model.projectRead(SCRIPT.project);
    model.workflowsListed(scriptSummaries());
    return [model, model.act({ kind: "open" })];
  }

  /** The follow-up a person is on, once a report says whose change it `includes`. */
  function followUp(includes?: string): NewRun {
    const [model, opening] = following(FINISHED);
    saysWhere(model, opening, includes);
    return model;
  }

  function saysWhere(model: NewRun, reaction: Reaction, includes?: string): void {
    const { question, params } = questionOf(reaction);
    const follows = { run: String(params.follows), includes };
    model.checked(question, { ...reportOf(params, "readiness", {}), follows });
  }

  // Its own request is done and its commit needs no fix, so the box is empty and the start goes out
  // at once. It names no commit, so the daemon looks where the change is when it has the start.
  it("starts where the daemon says", () => {
    const model = followUp(FINISHED.id);
    const title = model.title();
    expect(titleText(title)).toBe("Follow-up run in payments-api from yunta/round-refunds");
    expect(title.fromChanged).toBe(false);
    expect(title.note).toBe("Starts from the change of the finished run and delivers it as well.");
    expect(model.notice()).toBeNull();
    model.act({ kind: "type", field: { kind: "text" }, text: "Round credits too" });
    const start = sentBy(model.act({ kind: "start" }));
    expect(start?.kind).toBe("start");
    expect(start?.params).toMatchObject({
      follows: FINISHED.id,
      idempotency_key: "key-0",
      request: "Round credits too",
    });
    expect(start?.params.base ?? null).toBeNull();
  });

  // The daemon answers a key it knows with the run it has, whatever the request says by then.
  it("sends each request under a key of its own", () => {
    const model = followUp(FINISHED.id);
    const keyOf = (text: string) => {
      model.act({ kind: "type", field: { kind: "text" }, text });
      const start = sentBy(model.act({ kind: "start" }));
      model.startFailed({ code: "unavailable", problem: "The connection dropped." });
      return start?.params.idempotency_key;
    };
    const first = keyOf("Round credits too");
    expect(first).toBeTruthy();
    expect(keyOf("Round debits too")).not.toBe(first);
    expect(keyOf("Round credits too")).toBe(first);
  });

  it("starts from the project's branch once that has the change", () => {
    const model = followUp();
    expect(titleText(model.title())).toBe("Follow-up run in payments-api from main");
    expect(model.title().note).toBe(
      "Your project's branch has everything the finished run delivered.",
    );
    expect(model.startFromPicker()?.branches[0]).toMatchObject({ branch: "main", picked: true });
  });

  // A run that stopped or changed nothing leaves the change it started from. Neither of its own
  // names leads there, so the screen names the run that made it.
  it.each([
    [
      { ...FINISHED, outcome: "no_changes" as const, follows: AFTER_FIRST },
      "Follow-up run in payments-api from run 5K2C9X",
      "Starts from the change of that run and delivers it as well.",
    ],
    [
      { ...STOPPED, follows: AFTER_FIRST },
      "Run a correction in payments-api from run 5K2C9X",
      "Starts from the change of that run, like the stopped one, and delivers it as well.",
    ],
  ])("starts from the change the earlier one started from", (earlier, title, note) => {
    const [model, opening] = following(earlier);
    expect(model.title().from, "no report says where yet").toBeNull();
    saysWhere(model, opening, FIRST);
    expect(titleText(model.title())).toBe(title);
    expect(model.title().note).toBe(note);
    const [first] = model.startFromPicker()?.branches ?? [];
    expect(first).toEqual({ branch: "run 5K2C9X", note: "Finished run", picked: true });
  });

  // A change that is no longer in the repository starts nothing, and the way out is a branch, so
  // the title still names the place and the picker opens from it.
  it.each([
    [FINISHED, "yunta/round-refunds"],
    [{ ...STOPPED, follows: AFTER_FIRST }, "run 5K2C9X"],
  ])("can start from a branch when the change is gone", (earlier, place) => {
    const [model, opening] = following(earlier);
    expect(model.title().from, "no report says where yet").toBeNull();
    answerTo(model, opening, null);
    expect(model.notice()).not.toBeNull();
    expect(model.title().from).toBe(place);
    const asks = model.act({ kind: "start_from", branch: "main" });
    expect(sentBy(asks)?.params).toMatchObject({ base: "main" });
    answerTo(model, asks, "def5678");
    expect(model.notice()).toBeNull();
  });

  it("can leave the change of the finished run, and take it back", () => {
    const model = followUp(FINISHED.id);
    const offered = () => model.startFromPicker()?.branches.slice(0, 2);
    const rows = (change: boolean) => [
      { branch: "yunta/round-refunds", note: "Finished run", picked: change },
      { branch: "main", note: "Project default", picked: !change },
    ];
    expect(offered()).toEqual(rows(true));
    saysWhere(model, model.act({ kind: "start_from", branch: "main" }));
    expect(offered()).toEqual(rows(false));
    expect(titleText(model.title())).toBe("Follow-up run in payments-api from main");
    model.act({ kind: "start_from", branch: "yunta/round-refunds" });
    model.act({ kind: "type", field: { kind: "text" }, text: "Round credits too" });
    const start = sentBy(model.act({ kind: "start" }));
    expect(start?.kind).toBe("start");
    expect(start?.params.base ?? null).toBeNull();
  });
});

describe("a branch that is gone", () => {
  // With no base at all the daemon would start from the project's branch.
  it("is named in the start of a new run, for the daemon to refuse", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "pick_workflow", workflow: "release" });
    answerTo(model, model.act({ kind: "start_from", branch: "fix" }), null);
    const sent = model.act({ kind: "start" });
    expect(sentBy(sent)).toMatchObject({ kind: "start", params: { base: "fix" } });
  });

  // A correction starts from a commit the screen compared with the stopped run's, and a branch can
  // come back at that very commit.
  it("keeps a correction on the screen until a check finds its commit", () => {
    const model = correction();
    answerTo(model, model.act({ kind: "start_from", branch: "fix" }), null);
    const kept = answerTo(model, model.act({ kind: "start" }), null);
    expect(kept).toEqual({ send: [], focus: null });
    expect(model.notice()?.says).toHaveLength(1);
    const sent = answerTo(model, model.act({ kind: "start" }), "fed9876");
    expect(sentBy(sent)).toMatchObject({ kind: "start", params: { base: "fed9876" } });
  });
});

describe("a search of workflows", () => {
  // Enter takes the first row, so a person who types the name of a workflow gets that one.
  it("puts the closest first, whatever the names and the descriptions before it hold", () => {
    const [listed] = scriptSummaries();
    if (!listed) throw new Error("the script has workflows");
    const model = NewRun.of(TARGET);
    model.workflowsListed(
      [
        ["acme/release", "Cut a release of the pack"],
        ["acme/release-notes", "Write the notes"],
        ["acme/ship", "Tag a release"],
        ["announce", "Publish the notes of a release"],
        ["prerelease", "Cut a candidate"],
        ["release", "Publish a version"],
      ].map(([name = "", description = ""]) => ({ ...listed, name, description })),
    );
    const found = (search: string) =>
      model.workflowPicker(search).flatMap((group) => group.rows.map((row) => row.name));
    expect(found("release")).toEqual([
      "release",
      "prerelease",
      "announce",
      "acme/release",
      "acme/release-notes",
      "acme/ship",
    ]);
    expect(found("Ship")).toEqual(["acme/ship"]);
    expect(found("acme/release")[0]).toBe("acme/release");
    expect(found("rel")[0]).toBe("acme/release");
  });
});

describe("a choice", () => {
  // Choosing none is choosing the default, so only a choice with no default offers it.
  it.each([
    [undefined, true],
    ["slow", false],
  ])("whose default is %s offers to choose none: %s", (byDefault, offers) => {
    const workflows = scriptSummaries().map((workflow) => ({
      ...workflow,
      inputs: (workflow.inputs ?? []).map((input) =>
        input.name === "speed" ? { ...input, default: byDefault } : input,
      ),
    }));
    const model = NewRun.of(TARGET);
    model.workflowsListed(workflows);
    model.act({ kind: "pick_workflow", workflow: "ship" });
    const control = model.options().find((option) => option.input === "speed")?.control;
    if (control?.kind !== "choice") throw new Error("speed is no choice");
    expect(control.choices.some((choice) => choice.value === "")).toBe(offers);
  });
});

describe("the models", () => {
  type Plan = NonNullable<PreflightReport["execution"]>;
  type Blocked = NonNullable<Plan["providers"][number]["blocked"]>;

  const NOT_INSTALLED = {
    code: "provider_binary_not_found",
    message: "its program is not on `PATH`",
    fix: "install it",
  };

  /** A verdict that finds `issues`, on a machine where no session of `providers` starts. */
  function verdict(providers: string[], issues: Verdict["issues"] = [], stop = NOT_INSTALLED) {
    const blocked: [string, Blocked][] = providers.map((id) => [id, { run: stop }]);
    return { issues, cannot_launch: Object.fromEntries(blocked) } satisfies Verdict;
  }

  /** A New run on `workflow`, whose reports have their plan as `change` leaves it. */
  class OnWorkflow {
    readonly model = NewRun.of(TARGET);
    private asked: Extract<Call, { kind: "preflight" }> | null = null;

    constructor(
      workflow: string,
      private readonly change: (plan: Plan) => void = () => {},
      private readonly lists = SCRIPT.lists,
    ) {
      this.model.projectRead(SCRIPT.project);
      this.react(this.model.workflowsListed(scriptSummaries()));
      this.act({ kind: "open" });
      this.act({ kind: "pick_workflow", workflow });
    }

    act(action: Action) {
      this.react(this.model.act(action));
    }

    private react({ send }: Reaction) {
      for (const call of send) {
        if (call.kind === "list_models") {
          this.react(this.model.modelsListed(call.refresh, this.lists));
        } else if (call.kind === "preflight") {
          this.asked = call;
        }
      }
    }

    report(said: Verdict = {}): this {
      if (!this.asked) throw new Error("no question to answer");
      const report = reportOf(this.asked.params, "readiness", said);
      if (!report.execution) throw new Error("the report has a plan");
      this.change(report.execution);
      this.react(this.model.checked(this.asked.question, report));
      return this;
    }

    /** What the last question picks, as `step role: model effort`. */
    picks() {
      return (this.asked?.params.models ?? []).map(({ step, role, model, effort }) => {
        const whose = [step, role].filter(Boolean).join(" ");
        return [`${whose}: ${model}`, effort].filter(Boolean).join(" ");
      });
    }

    pill() {
      const pill = this.model.pills().find((each) => each.kind === "model");
      return pill && [pill.label, pill.state];
    }

    waysOut() {
      return this.model.notice()?.waysOut.map(wayOutLabel);
    }

    openRow(label: string): RowModels {
      const { all, rows } = this.steps();
      const row = had([...(all ? [all] : []), ...rows].filter((each) => each.label === label));
      this.act({ kind: "models", action: { kind: "enter", sessions: row.sessions } });
      const picker = this.model.modelPicker(SCRIPT.now);
      if (picker?.kind !== "models") throw new Error("the picker lists no models");
      return picker;
    }

    steps(): StepModels {
      this.act({ kind: "models", action: { kind: "open" } });
      const picker = this.model.modelPicker(SCRIPT.now);
      if (picker?.kind !== "steps") throw new Error("the picker lists no steps");
      return picker;
    }

    pick(row: string, model: string) {
      const rows = this.openRow(row).models.sections.flatMap(shownRows);
      const { picks } = had(rows.filter((each) => each.label === model));
      this.act({ kind: "models", action: { kind: "picker", action: { kind: "pick", picks } } });
      this.act({ kind: "models", action: { kind: "close" } });
    }

    /** The rows of the picker: their steps, what they run with and why they cannot start. */
    rows() {
      return this.steps().rows.map(({ label, reads, changed, stop }) => [
        label,
        `${reads}${changed ? ", changed" : ""}${stop ? `: ${stop}` : ""}`,
      ]);
    }
  }

  /** The item at `at`, which there is. */
  function had<T>(all: readonly T[], at = 0): T {
    const one = all[at];
    if (one === undefined) throw new Error(`there is no ${at}`);
    return one;
  }

  // A provider that has not said which version a rule stands for leaves the words of the rule.
  it.each([
    ["Latest Opus", "high", "Latest Opus · High"],
    ["Latest Opus", null, "Latest Opus"],
    ["Claude Code default", "xhigh", "Claude Code default · Extra high"],
    ["Claude Code default", null, "Claude Code default"],
  ])("reads as its rule while nobody knows its version: %s, %s", (rule, effort, label) => {
    const run = new OnWorkflow("tidy", ({ agent_profiles: profiles }) => {
      profiles[1] = { ...had(profiles, 1), rule, effort, model: null };
    });
    expect(run.report().pill()).toEqual([label, "default"]);
  });

  // A review changes nothing in the project, so its steps do not make its model the main one, nor
  // do they when they are more than the others.
  it("name on the pill the one of most steps with one session", () => {
    const run = new OnWorkflow("acme/build", ({ steps }) => {
      const like = (at: number, path: string) => ({ ...had(steps, at), path });
      steps.push(like(2, "review-again"), like(2, "review-more"), like(1, "document"));
    });
    expect(run.report().pill()).toEqual(["GPT 6.2 Sol and 2 more", "default"]);
    run.pick("implement, document", "Gemini 4 Neon");
    expect(run.pill()).toEqual(["Gemini 4 Neon and 2 more", "changed"]);
  });

  it("have no pill and no picker in a run with no agent", () => {
    const run = new OnWorkflow("check");
    expect(run.pill(), "no report says yet").toBeUndefined();
    run.report();
    expect(run.pill()).toBeUndefined();
    run.act({ kind: "models", action: { kind: "open" } });
    expect(run.model.modelPicker(SCRIPT.now)).toBeNull();
  });

  const NO_CLAUDE = {
    kind: { code: "provider", provider: "claude", issue: "provider_binary_not_found" },
    message: "this is wrong",
    fix: "do that",
  } as PreflightReport["issues"][number];

  // It stops the models behind it alone, as a program that is not installed does.
  it("offer another one and to check again when a gateway does not answer", () => {
    const issue = { ...NO_CLAUDE, kind: { code: "gateway_unavailable", provider: "claude" } };
    const run = new OnWorkflow("tidy").report(
      verdict(["claude"], [issue as PreflightReport["issues"][number]]),
    );
    expect(run.model.notice()?.says).toEqual([{ lead: "This is wrong.", text: "Do that." }]);
    expect(run.waysOut()).toEqual(["Use GPT 6.2 Sol", "Check again"]);
  });

  // Reviewers the configuration gives one model are wrong before a person picks any. What the
  // person writes in a field stays when the models are cleared, so it gives nothing to clear.
  it("are not offered to clear while a person chose none", () => {
    const kind = { code: "override_invalid", rule: "reviewers_share_model" };
    const issue = { ...NO_CLAUDE, kind } as PreflightReport["issues"][number];
    const run = new OnWorkflow("tidy");
    run.act({ kind: "type", field: { kind: "input", name: "scope" }, text: "docs" });
    run.act({ kind: "leave_field" });
    run.report({ issues: [issue] });
    expect(run.model.notice()?.says).toEqual([{ lead: "This is wrong.", text: "Do that." }]);
    expect(run.waysOut()).toEqual([]);
  });

  // Nothing is offered that a pick would not settle: no provider launches, or what stops a step is
  // a fallback of its profile.
  it.each([
    ["tidy", ["claude", "codex", "antigravity"]],
    ["acme/build", ["claude"]],
  ])("offer no other one when none starts the run: %s without %s", (workflow, providers) => {
    const run = new OnWorkflow(workflow).report(verdict(providers, [NO_CLAUDE]));
    expect(run.waysOut()).toEqual(["Check again"]);
    expect(run.pill()?.[1]).toBe("problem");
  });

  // When no profile launches, the first provider that can gives its default, or the next one the
  // organization allows.
  it.each([
    [["fixer", "reviewer", "builder"], "", "Use GPT 6.2 Sol"],
    [["reviewer"], "", "Use GPT 6.3 Astra"],
    [["reviewer"], "gpt-6.3-astra", "Use GPT 6.2 Sol"],
  ])(
    "offer the one of an agent profile, else the first of a provider: %s",
    (names, refused, offered) => {
      const lists = SCRIPT.lists.map((list, at) =>
        at === 1 ? { ...list, refused: [refused] } : list,
      );
      const declared = (plan: Plan) => {
        plan.agent_profiles = plan.agent_profiles.filter(({ name }) => names.includes(name));
      };
      const run = new OnWorkflow("tidy", declared, lists).report(verdict(["claude"], [NO_CLAUDE]));
      expect(run.waysOut()).toEqual([offered, "Check again"]);
    },
  );

  it.each([
    ["provider_binary_not_found", "Not installed"],
    ["provider_login_missing", "Not signed in"],
    ["policy_provider_denied", "Not allowed by your organization"],
    ["fallback_cannot_launch", "Fallback not available"],
    ["person_loads_from_remote", "Its program is not on `PATH`."],
  ])("say in a few words why a step cannot start: %s", (code, words) => {
    const run = new OnWorkflow("acme/build");
    run.report(verdict(["codex"], [], { ...NOT_INSTALLED, code }));
    expect(run.rows()[1]).toEqual(["implement", `GPT 6.2 Sol · Medium: ${words}`]);
  });

  // A picked model takes the place of the profile's and leaves its fallbacks, which the daemon still
  // has to launch.
  it("picked for a step do not settle its fallback", () => {
    const run = new OnWorkflow("deep").report(verdict(["codex"]));
    run.pick("plan, implement", "Sonnet 5.6");
    run.pick("fix", "Sonnet 5.6");
    const sonnet = "Sonnet 5.6 · Medium, changed";
    expect(
      run
        .report(verdict(["codex"]))
        .rows()
        .slice(0, 2),
    ).toEqual([
      ["plan, implement", sonnet],
      ["fix", `${sonnet}: Fallback not available`],
    ]);
  });

  it("keeps separate picks for roles assigned to the same profile", () => {
    const run = new OnWorkflow("acme/build", ({ steps }) => {
      for (const step of steps) {
        for (const seat of step.seats) {
          seat.binding = { role: seat.agent_profile, source: "project" };
          seat.agent_profile = "builder";
        }
      }
    });
    expect(run.report().rows()).toEqual([
      ["plan, review", "GPT 6.2 Sol · Medium"],
      ["implement", "GPT 6.2 Sol · Medium"],
      ["review, second reviewer", "GPT 6.2 Sol · Medium"],
    ]);
    run.pick("plan, review", "Sonnet 5.6");
    expect(run.picks()).toEqual(["reviewer: claude-sonnet-5-6"]);
    run.pick("review, second reviewer", "Haiku 5.5");
    expect(run.picks()).toEqual(["reviewer: claude-sonnet-5-6", "reviewer-alt: claude-haiku-5-5"]);
  });

  it("picks a repeated reviewer by its own evidence key when a workflow sets the model", () => {
    const run = new OnWorkflow("twins", ({ agent_profiles: profiles, steps }) => {
      const name = "workflow-role-1";
      profiles.push({ ...had(profiles, 1), name, workflow_role: "reviewer" });
      for (const seat of had(steps, 1).seats) {
        seat.binding = { role: "reviewer", source: "workflow" };
        seat.agent_profile = name;
      }
    });
    run.report().pick("review", "Sonnet 5.6");
    expect(run.picks()).toEqual(["review review-1: claude-sonnet-5-6"]);
    run.pick("review, second reviewer", "Haiku 5.5");
    expect(run.picks()).toEqual([
      "reviewer: claude-sonnet-5-6",
      "review review-2: claude-haiku-5-5",
    ]);
  });

  // An agent profile can be the first reviewer of one step and the second of another.
  it("say in their row which reviewer it is in each step", () => {
    const run = new OnWorkflow("acme/build", ({ steps }) => {
      const review = had(steps, 2);
      steps.push({ ...review, path: "review-again", seats: review.seats.toReversed() });
    });
    expect(
      run
        .report()
        .rows()
        .map(([label]) => label),
    ).toEqual([
      "plan, review, review-again (second reviewer)",
      "implement",
      "review (second reviewer), review-again",
    ]);
  });

  it("say so when the reviewers must differ in provider", () => {
    const run = new OnWorkflow("deep", ({ steps }) => {
      steps[3] = { ...had(steps, 3), distinct: "provider" };
      steps.push({ ...had(steps, 3), path: "audit-again" });
    });
    expect(run.report().steps().keep).toBe(
      "audit and audit-again keep their own models: their reviewers must not share a provider.",
    );
    const { sections } = run.openRow("audit, audit-again, second reviewer").models;
    const uses = "reviewer runs on Claude Code, and this step asks for different providers";
    const reasons = had(sections).rows.map((row) => row.forbidden);
    expect(reasons).toEqual([uses, uses, uses]);
    expect(had(sections, 1).rows.map((row) => row.forbidden)).toEqual([null, null]);
  });

  // A model for all steps reaches the work of an agent profile that also reviews beside others that must
  // differ, so that review has a row of its own. A pick for the rest leaves it as it was.
  it("have a row for the review of an agent profile that works in other steps too", () => {
    const run = new OnWorkflow("deep", ({ steps }) => {
      const audit = had(steps, 3);
      const seats = [{ role: "builder", agent_profile: "builder" }, had(audit.seats, 1)];
      steps[3] = { ...audit, seats };
    });
    run.report().pick("All steps", "Sonnet 5.6");
    const sonnet = "Sonnet 5.6 · Medium, changed";
    expect(run.rows()).toEqual([
      ["plan, implement", sonnet],
      ["audit", "GPT 6.2 Sol · Medium"],
      ["fix", sonnet],
      ["audit, second reviewer", "Antigravity default"],
    ]);
    expect(run.picks()).toEqual([": claude-sonnet-5-6"]);

    run.pick("fix", "Haiku 5.5");
    expect(run.picks()).toEqual([
      "plan builder: claude-sonnet-5-6",
      "implement builder: claude-sonnet-5-6",
      "fixer: claude-haiku-5-5",
    ]);
    run.pick("audit", "Opus 5.6");
    expect(run.picks()).toEqual([
      "builder: claude-sonnet-5-6",
      "fixer: claude-haiku-5-5",
      "audit builder: claude-opus-5-6",
    ]);
  });

  // What a person set for a workflow goes out with the first question about it, before a report
  // says which steps it has.
  it("of a workflow come back with it", () => {
    const run = new OnWorkflow("acme/build").report();
    run.pick("plan, review", "Sonnet 5.6");
    const picked = ["reviewer: claude-sonnet-5-6"];
    expect(run.picks()).toEqual(picked);
    run.act({ kind: "pick_workflow", workflow: "tidy" });
    expect(run.picks(), "tidy has none of its own").toEqual([]);
    run.act({ kind: "pick_workflow", workflow: "acme/build" });
    expect(run.picks()).toEqual(picked);
  });

  // Each session is named by itself where a pick for the role would reach the reviewer in
  // another row.
  it("leave the second reviewer of a step as it was when the first is picked", () => {
    const run = new OnWorkflow("twins", ({ steps }) => {
      const seats = [{ role: "reviewer", agent_profile: "reviewer" }];
      steps.push({ ...had(steps), path: "tidy", seats });
    });
    run.report().pick("review, tidy", "Sonnet 5.6");
    expect(run.picks()).toEqual([
      "review review-1: claude-sonnet-5-6",
      "tidy reviewer: claude-sonnet-5-6",
    ]);
    run.pick("review, second reviewer", "Haiku 5.5");
    expect(run.picks()).toEqual([
      "reviewer: claude-sonnet-5-6",
      "review review-2: claude-haiku-5-5",
    ]);
  });

  // What takes over is the first of the list, an agent profile or a model, on another account that has
  // quota.
  it.each([
    [[], ["claude"], "the run stops and asks you"],
    [["fixer"], ["claude"], "the run stops and asks you"],
    [["fixer", "builder"], ["claude"], "tidy goes on with GPT 6.2 Sol"],
    [["builder"], ["claude", "codex"], "the run stops and asks you"],
    [["builder", "reviewer-alt"], ["claude", "codex"], "tidy goes on with Antigravity default"],
    [["fixer", "a model", "builder"], ["claude"], "tidy goes on with GPT 6.3 Astra"],
    [["a model nobody listed"], ["claude"], "tidy goes on with Latest GPT Astra"],
    [["a model"], ["claude", "codex"], "the run stops and asks you"],
  ])("name the fallback that still has quota: %s without %s", (names, spent, next) => {
    const listed = { kind: "model", provider: "codex", rule: "Latest GPT Astra" } as const;
    const model = {
      provider: "codex",
      cli: "codex",
      id: "gpt-6.3-astra",
      name: "GPT 6.3 Astra",
    } as const;
    const models: Record<string, ExecutionFallback> = {
      "a model": { ...listed, model },
      "a model nobody listed": listed,
    };
    const run = new OnWorkflow("tidy", ({ agent_profiles: profiles }) => {
      const fallback = names.map(
        (name) => models[name] ?? ({ kind: "agent_profile", name } as const),
      );
      profiles[1] = { ...had(profiles, 1), fallback };
    });
    run.report({ ran_out_ms_ago: Object.fromEntries(spent.map((id) => [id, 0])) });
    expect(run.model.warnings(SCRIPT.now)).toEqual([
      `Claude Code ran out of quota just now. If it still has none, ${next}.`,
    ]);
  });

  // Coming back asks again, and until then the picker works with what the report says.
  it("are asked for again on the way back when a question about them fails", () => {
    const model = NewRun.of(TARGET);
    const asked = ({ send }: Reaction) =>
      send.flatMap((call) => (call.kind === "list_models" ? [call.refresh] : []));
    model.workflowsListed(scriptSummaries());
    expect(asked(model.act({ kind: "open" }))).toEqual(["never"]);
    model.modelsUnlisted("never");
    model.act({ kind: "leave" });
    expect(asked(model.act({ kind: "open" }))).toEqual(["never"]);
    expect(asked(model.modelsListed("never", SCRIPT.lists))).toEqual(["when_old"]);
    model.modelsUnlisted("when_old");
    model.act({ kind: "leave" });
    expect(asked(model.act({ kind: "open" }))).toEqual(["when_old"]);
  });
});

describe("asking at every gate", () => {
  // No report lists the gates of a called workflow, and an agent of its own may settle them. The
  // route folds that call with the steps that wait on the same one.
  it.each([false, true])("is on offer where a called workflow has agents, folded: %s", (folded) => {
    const model = opened(NewRun.of(TARGET));
    const asks = questionOf(model.act({ kind: "pick_workflow", workflow: "release" }));
    const report = reportOf(asks.params, "readiness", {});
    const call = report.outline?.stops[1];
    expect(call?.kind).toBe("call");
    if (call && folded) call.kind = "undecided";
    model.checked(asks.question, report);
    const pill = model.pills().find((each) => each.kind === "decisions");
    expect(pill).toMatchObject({ label: "Asks when needed", state: "default" });
  });

  it("is on offer for a run too long to list, since the rest may call one", () => {
    const model = opened(NewRun.of(TARGET));
    const asks = questionOf(model.act({ kind: "pick_workflow", workflow: "tidy" }));
    model.checked(asks.question, reportOf(asks.params, "readiness", { truncated: true }));
    const pill = model.pills().find((each) => each.kind === "decisions");
    expect(pill).toMatchObject({ label: "Asks when needed", state: "default" });
  });
});

describe("what the daemon answers", () => {
  it("paints an error with no report in its own words until the request changes", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    const failed = model.startFailed({
      code: "unavailable",
      problem: "the daemon is shutting down",
    });
    expect(model.notice()?.says).toEqual([{ lead: "The daemon is shutting down.", text: "" }]);
    expect(failed.focus).toEqual({
      kind: "way_out",
      wayOut: { at: "here", remedy: { kind: "try_again" } },
    });
    model.act({ kind: "type", field: TEXT, text: "Fix it well" });
    model.act({ kind: "leave_field" });
    expect(model.notice()).toBeNull();
  });

  it.each([
    ["commands.test is missing", "commands.test is missing."],
    ["workflow: not a name", "Workflow: not a name."],
  ])("reads %s as a sentence that keeps a name of the code as it is", (problem, said) => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    model.startFailed({ code: "invalid", problem });
    expect(model.notice()?.says).toEqual([{ lead: said, text: "" }]);
  });

  it("drops what the last start failed with when it is asked to check again", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    model.startFailed({ code: "unavailable", problem: "the daemon is in maintenance" });
    expect(model.notice()).not.toBeNull();
    const again = model.act({ kind: "take", remedy: { kind: "check_again" } });
    expect(sentBy(again)?.kind).toBe("preflight");
    expect(model.notice()).toBeNull();
  });

  it("asks again on the way back when a refusal landed with nobody on the screen", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    const start = sentBy(model.act({ kind: "start" }));
    if (start?.kind !== "start") {
      throw new Error("nothing was started");
    }
    model.act({ kind: "leave" });
    model.startFailed(refusalOf(start.params, { issues: [NO_COMMIT] }));
    expect(sentBy(model.act({ kind: "open" }))?.kind).toBe("preflight");
  });

  // A person who writes before the list arrives has seen no workflow, so no press starts one for
  // them. A correction knows its own.
  it("starts nothing before the workflows are listed", () => {
    const model = NewRun.of(TARGET);
    model.act({ kind: "open" });
    model.act({ kind: "type", field: TEXT, text: "Round refunds" });
    expect(model.awaitsWorkflows()).toBe(true);
    expect(model.act({ kind: "start" })).toEqual({ send: [], focus: null });
    model.workflowsListed(scriptSummaries());
    expect(model.awaitsWorkflows()).toBe(false);
    expect(sentBy(model.act({ kind: "start" }))?.kind).toBe("start");
    expect(NewRun.following(TARGET, STOPPED, "key").awaitsWorkflows()).toBe(false);
  });

  it("keeps the workflow and the text on screen when a list arrives again in another order", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Half a wor" });
    const again = model.workflowsListed(scriptSummaries().toReversed());
    expect(model.workflow()).toBe("acme/build");
    expect(model.textBox()).toMatchObject({ text: "Half a wor" });
    expect(again.focus).toBeNull();
  });

  it("asks again after a check that failed, once something is held", () => {
    const model = NewRun.of(TARGET);
    model.workflowsListed(scriptSummaries());
    const first = model.act({ kind: "open" });
    expect(sentBy(model.act({ kind: "leave_field" }))).toBeNull();
    const silent = model.checkFailed(questionOf(first).question, {
      code: "unavailable",
      problem: "the daemon is shutting down",
    });
    expect(silent).toEqual({ send: [], focus: null });
    expect(model.notice()).toBeNull();
    expect(sentBy(model.act({ kind: "leave_field" }))?.kind).toBe("preflight");
  });

  it("retains per-intent idempotency key on draft starts and resets on edit or completion", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "pick_workflow", workflow: "tidy" });
    model.act({ kind: "type", field: TEXT, text: "Fix the crash" });
    model.act({ kind: "leave_field" });
    const first = sentBy(model.act({ kind: "start" }));
    const firstKey = first?.params.idempotency_key;
    expect(firstKey).toBeTruthy();

    // Retrying the same failed intent reuses the exact same key.
    model.startFailed({
      code: "unavailable",
      rule: "daemon_unreachable",
      problem: "Local daemon is not running.",
      fix: "Start it with `yunta daemon start`.",
    });
    expect(model.notice()?.says).toEqual([
      {
        lead: "Local daemon is not running.",
        text: "Start it with `yunta daemon start`.",
      },
    ]);
    expect(model.notice()?.waysOut.map(wayOutLabel)).toEqual(["Try again"]);
    const retried = sentBy(model.act({ kind: "take", remedy: { kind: "try_again" } }));
    expect(retried?.params.idempotency_key).toBe(firstKey);

    // Editing the request away and back resets the intent so a fresh key is minted.
    model.startFailed({ code: "internal", problem: "retry" });
    model.act({ kind: "type", field: TEXT, text: "Fix another crash" });
    model.act({ kind: "leave_field" });
    model.act({ kind: "type", field: TEXT, text: "Fix the crash" });
    model.act({ kind: "leave_field" });
    const edited = sentBy(model.act({ kind: "start" }));
    expect(edited?.params.idempotency_key).not.toBe(firstKey);
    expect(edited?.params.idempotency_key).toBeTruthy();

    // Completing a run resets the retained key even if the next run has an identical request.
    model.started();
    model.act({ kind: "open" });
    model.act({ kind: "pick_workflow", workflow: "check" });
    const check1 = sentBy(model.act({ kind: "start" }));
    model.started();
    model.act({ kind: "open" });
    const check2 = sentBy(model.act({ kind: "start" }));
    expect(check1?.params.idempotency_key).not.toBe(check2?.params.idempotency_key);
  });

  it("distinguishes lost response after send from pre-send and preflight errors", () => {
    for (const lostRule of ["daemon_disconnected", "request_timeout", "http_body"]) {
      const model = opened(NewRun.of(TARGET));
      model.act({ kind: "pick_workflow", workflow: "tidy" });
      model.act({ kind: "type", field: TEXT, text: "Fix the crash" });
      model.act({ kind: "leave_field" });
      const first = sentBy(model.act({ kind: "start" }));
      model.startFailed({
        code: "unavailable",
        rule: lostRule,
        problem: "Connection dropped.",
        fault_id: "flt_lost_1",
        data: { secret: "hidden" },
      });
      expect(model.notice()?.says).toEqual([
        {
          lead: "Yunta lost the connection before confirming whether the run started.",
          text: "Check runs.",
        },
      ]);
      expect(model.notice()?.waysOut.map(wayOutLabel)).toEqual(["Try again"]);
      const presented = model.failedError();
      expect(presented?.technical).toEqual({
        code: "unavailable",
        rule: lostRule,
        faultId: "flt_lost_1",
      });
      expect(JSON.stringify(presented)).not.toContain("hidden");

      const retry = sentBy(model.act({ kind: "take", remedy: { kind: "try_again" } }));
      expect(retry?.params.idempotency_key).toBe(first?.params.idempotency_key);
    }

    for (const preSendRule of [
      "daemon_unreachable",
      "daemon_start_timeout",
      "server_unreachable",
      "tls_untrusted",
      "network_unreachable",
      "daemon_closed",
    ]) {
      const model = opened(NewRun.of(TARGET));
      model.act({ kind: "pick_workflow", workflow: "tidy" });
      model.act({ kind: "type", field: TEXT, text: "Fix the crash" });
      model.act({ kind: "leave_field" });
      sentBy(model.act({ kind: "start" }));
      model.startFailed({
        code: "unavailable",
        rule: preSendRule,
        problem: "could not reach daemon",
        fix: "check daemon status",
      });
      expect(model.notice()?.says).toEqual([
        {
          lead: "Could not reach daemon.",
          text: "Check daemon status.",
        },
      ]);
      expect(model.notice()?.waysOut.map(wayOutLabel)).toEqual(["Try again"]);
    }

    // A preflight check failure during a correction never claims a run may have started.
    const model = correction();
    const asks = model.act({ kind: "start" });
    model.checkFailed(questionOf(asks).question, {
      code: "unavailable",
      rule: "daemon_disconnected",
      problem: "connection dropped during preflight",
    });
    expect(model.notice()?.says).toEqual([
      { lead: "Connection dropped during preflight.", text: "" },
    ]);
    expect(model.notice()?.waysOut.map(wayOutLabel)).toEqual(["Try again"]);
  });

  it.each([
    [
      "connection closed before headers",
      () => {
        throw new TypeError("fetch failed");
      },
    ],
    ["missing JSON-RPC result", () => new Response('{"jsonrpc":"2.0","id":1}')],
    ["invalid JSON-RPC payload", () => new Response("[]")],
    ["HTTP 408 timeout", () => new Response("Request Timeout", { status: 408 })],
    [
      "HTTP 504 gateway timeout",
      () => new Response("<html>Gateway Timeout</html>", { status: 504 }),
    ],
    ["truncated HTTP 200 body", () => new Response('{"jsonrpc":"2.0","id":1', { status: 200 })],
  ])(
    "treats real YuntaWebClient %s on run.start as lost response and retains idempotency_key",
    async (_label, makeResponse) => {
      const sentKeys: string[] = [];
      const fetchImpl = vi.fn(async (_url: RequestInfo | URL, init?: RequestInit) => {
        const rpc = JSON.parse(String(init?.body ?? "{}")) as {
          id: number;
          method: string;
          params?: Record<string, unknown>;
        };
        if (rpc.method === "run.start") {
          const key = rpc.params?.idempotency_key;
          if (typeof key === "string") {
            sentKeys.push(key);
          }
          return makeResponse();
        }
        const result =
          rpc.method === "run.preflight"
            ? reportOf(rpc.params as unknown as RunRequest, "readiness", {})
            : rpc.method === "provider.models"
              ? scriptLists({})
              : rpc.method === "workflow.usage"
                ? (scriptUsage(String(rpc.params?.workflow ?? "")) ?? { runs: [], steps: [] })
                : {};
        return new Response(JSON.stringify({ jsonrpc: "2.0", id: rpc.id, result }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      });
      const client = new YuntaWebClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
      const callSpy = vi
        .spyOn(yuntaClient, "call")
        .mockImplementation((method, params, options) => client.call(method, params, options));

      try {
        const model = opened(NewRun.of(TARGET));
        const draft = new Draft(model, "alice", new QueryClient());
        draft.act({ kind: "pick_workflow", workflow: "tidy" });
        draft.act({ kind: "type", field: TEXT, text: "Fix the crash" });
        draft.act({ kind: "leave_field" });
        draft.act({ kind: "start" });

        await vi.waitFor(() => {
          expect(model.notice()?.says).toEqual([
            {
              lead: "Yunta lost the connection before confirming whether the run started.",
              text: "Check runs.",
            },
          ]);
        });
        expect(sentKeys).toHaveLength(1);
        const [firstKey] = sentKeys;
        expect(firstKey).toBeTruthy();

        draft.act({ kind: "take", remedy: { kind: "try_again" } });
        await vi.waitFor(() => {
          expect(sentKeys).toEqual([firstKey, firstKey]);
        });
      } finally {
        callSpy.mockRestore();
      }
    },
  );
});
