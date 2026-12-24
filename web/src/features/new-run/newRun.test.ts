// Runs every case of the New run script on the bare `NewRun`, through what the screen reads and
// calls and nothing else, so a rule that fails here is the model's and not the screen's.
//
// A person step first finds what it takes in what the model offers, the way a person finds it on
// a screen, and a case no person could take fails.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { describe, expect, it } from "vitest";
import type { ProjectChoice } from "../../components/projectChoices";
import type { PreflightReport, RunRequest, RunView } from "../../protocol/generated";
import {
  type Action,
  type Call,
  type Field,
  type FieldView,
  type Focus,
  type ModelNote,
  type ModelRow,
  NewRun,
  nameAmong,
  PILL_NAMES,
  projectLabel,
  projectsToPick,
  type Question,
  type Reaction,
  type StepModels,
  TEXT,
  titleText,
  type WayOut,
  wayOutLabel,
} from "./newRun";
import {
  REQUEST_FIELD,
  refusalOf,
  reportOf,
  requestOf,
  SCRIPT,
  type ScriptCase,
  type Step,
  scriptSummaries,
  type Verdict,
} from "./newRunScript";

function fieldCalled(name: string): Field {
  return name === REQUEST_FIELD ? TEXT : { kind: "input", name };
}

/** The model with the calls it asked for and the focus it gave, as a screen keeps them. */
class Screen {
  readonly model = NewRun.of({ project: SCRIPT.project.name, workspace: null });
  /** Not yet taken by a `*_sent` step, oldest first. */
  readonly sent: Call[] = [];
  /** Every `run.preflight`, oldest first. */
  readonly asked: { question: Question; run: RunRequest }[] = [];
  starting: RunRequest | null = null;
  focus: Focus | null = null;

  constructor() {
    this.model.projectRead(SCRIPT.project);
    this.model.runsListed(SCRIPT.recent_runs);
    this.react(this.model.workflowsListed(scriptSummaries()));
  }

  act(action: Action) {
    this.react(this.model.act(action));
  }

  react({ send, focus }: Reaction) {
    if (send) {
      this.sent.push(send);
    }
    if (send?.kind === "preflight") {
      this.asked.push({ question: send.question, run: send.params });
    } else if (send) {
      this.starting = send.params;
    }
    this.focus = focus ?? this.focus;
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
      case "pick_model":
        return this.pickModel(step.path ?? null, step.runner ?? null);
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
        return this.model.started();
      case "preflight_sent":
      case "start_sent": {
        const { step: _step, ...sent } = step;
        const run = requestOf(sent);
        const call = this.sent.shift();
        return expect(call).toEqual(
          step.step === "preflight_sent"
            ? {
                kind: "preflight",
                question: expect.any(Number),
                params: { ...run, mode: "readiness" },
              }
            : { kind: "start", params: { ...run, return_after_commit: true } },
        );
      }
      case "nothing_sent":
        return expect(this.sent).toEqual([]);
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
      case "summary_says":
        return expect(this.model.outline()?.summary).toBe(step.words);
      case "stops_show":
        return expect(this.model.outline()?.stops.map((stop) => stop.label)).toEqual(step.stops);
      case "warnings_show":
        return expect(this.model.warnings()).toEqual(step.words);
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
      default: {
        const unknown: never = step;
        throw new Error(`no step ${JSON.stringify(unknown)}`);
      }
    }
  }

  pickModel(path: string | null, runner: string | null) {
    const free = (rows: ReadonlyArray<ModelRow>) =>
      rows.filter((row) => row.note?.kind !== "cannot_launch").map((row) => row.runner);
    const picker = this.model.modelPicker();
    let offered: (string | null)[] = [];
    if (picker?.kind === "step") {
      offered = path === null || path === picker.step ? free(picker.rows) : [];
    } else if (path === null) {
      offered = free(picker?.all ?? []);
    } else {
      const models = picker?.steps.find((step) => step.step === path)?.models;
      offered = models?.kind === "open" ? free(models.rows) : [];
    }
    expect(offered).toContain(runner);
    this.act({ kind: "pick_model", step: path, runner });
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

function run(scriptCase: ScriptCase) {
  const screen = new Screen();
  for (const [index, step] of scriptCase.steps.entries()) {
    try {
      screen.take(step);
    } catch (failure) {
      if (failure instanceof Error) {
        failure.message = `step ${index + 1} ${JSON.stringify(step)}: ${failure.message}`;
      }
      throw failure;
    }
  }
  expect(screen.sent, "the case ends with requests it does not state").toEqual([]);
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
  if (reaction.send?.kind !== "preflight") {
    throw new Error(`expected a question, got ${JSON.stringify(reaction)}`);
  }
  const { question, params } = reaction.send;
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
    expect(send).toBeNull();
    expect(focus?.kind).toBe("way_out");
    const notice = model.notice();
    expect(notice?.says).toEqual([{ lead, text }]);
    expect(notice?.waysOut.map(wayOutLabel)).toEqual([wayOut]);
  });
});

describe("a correction", () => {
  it("starts from the stopped run's request and holds its workflow", () => {
    const model = opened(NewRun.following(TARGET, STOPPED, "key"));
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

  it("asks before it repeats the stopped run's own commit, and every start carries one key", () => {
    const model = correction();
    const withheld = answerTo(model, model.act({ kind: "start" }));
    expect(model.notice()?.says[0]?.lead).toBe("The commit has not changed.");
    expect(withheld).toEqual({
      send: null,
      focus: {
        kind: "way_out",
        wayOut: { at: "here", remedy: { kind: "repeat_commit" } },
      },
    });
    const start = model.act({ kind: "take", remedy: { kind: "repeat_commit" } });
    expect(model.notice()).toBeNull();
    expect(start.send?.kind).toBe("start");
    expect(start.send?.params).toMatchObject({ follows: STOPPED.id, idempotency_key: "key" });
    model.startFailed({ fix: "try again later" });
    const again = model.act({ kind: "take", remedy: { kind: "try_again" } });
    expect(again.send?.params).toEqual(start.send?.params);
  });

  // The project's branch can move between the question and the press, so what repeats a commit
  // names it. It is one more place to start from: the title says it, and a branch takes it back.
  it("repeats the stopped run's commit until a branch is picked", () => {
    const model = correction();
    answerTo(model, model.act({ kind: "start" }));
    const repeat = model.act({ kind: "take", remedy: { kind: "repeat_commit" } });
    expect(repeat.send?.params).toMatchObject({ base: STOPPED.base_sha });
    model.startFailed({ fix: "try again later" });
    const title = model.title();
    expect(titleText(title)).toBe("Run a correction in payments-api from the same commit");
    expect(title.fromChanged).toBe(true);
    model.act({ kind: "start_from", branch: "main" });
    const asks = model.act({ kind: "start" });
    expect(answerTo(model, asks).send, "it asks before it repeats it again").toBeNull();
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
      expect(asks.send?.kind).toBe("preflight");
      expect(model.isStarting()).toBe(true);
      expect(model.startLabel()).toBe("Starting…");
      const start = answerTo(model, asks, "def5678");
      expect(start.send?.params).toMatchObject({ follows: STOPPED.id, base: "def5678" });
      expect(model.notice()).toBeNull();
      model.startFailed({ fix: "try again later" });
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
    expect(start.send?.kind).toBe("start");
    expect(start.send?.params).toMatchObject({ with_changes: true });
  });

  it("says why it could not learn its commit, and can be sent again", () => {
    const model = correction();
    const asks = model.act({ kind: "start" });
    if (asks.send?.kind !== "preflight") throw new Error("the start asks");
    const failed = model.checkFailed(asks.send.question, { fix: "the daemon is shutting down" });
    expect(model.notice()?.says).toEqual([{ lead: "The daemon is shutting down.", text: "" }]);
    const wayOut: WayOut = { at: "here", remedy: { kind: "try_again" } };
    expect(failed).toEqual({ send: null, focus: { kind: "way_out", wayOut } });
    const again = model.act({ kind: "take", remedy: { kind: "try_again" } });
    expect(answerTo(model, again, "def5678").send?.kind).toBe("start");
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
      expect(answerTo(model, asks, commit).send?.kind === "start").toBe(starts);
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
      send: null,
      focus: { kind: "way_out", wayOut: checkAgain },
    });
    const back = model.act({ kind: "start" });
    const start = answerTo(model, back, "def5678", targetIn("shop-payments"));
    expect(model.notice()).toBeNull();
    expect(start.send?.kind).toBe("start");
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

  function saysWhere(model: NewRun, { send }: Reaction, includes?: string): void {
    if (send?.kind !== "preflight") throw new Error("a question goes out");
    const follows = { run: String(send.params.follows), includes };
    model.checked(send.question, { ...reportOf(send.params, "readiness", {}), follows });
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
    const { send } = model.act({ kind: "start" });
    expect(send?.kind).toBe("start");
    expect(send?.params).toMatchObject({
      follows: FINISHED.id,
      idempotency_key: "key",
      request: "Round credits too",
    });
    expect(send?.params.base ?? null).toBeNull();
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
    expect(asks.send?.params).toMatchObject({ base: "main" });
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
    const { send } = model.act({ kind: "start" });
    expect(send?.kind).toBe("start");
    expect(send?.params.base ?? null).toBeNull();
  });
});

describe("a branch that is gone", () => {
  // With no base at all the daemon would start from the project's branch.
  it("is named in the start of a new run, for the daemon to refuse", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "pick_workflow", workflow: "release" });
    answerTo(model, model.act({ kind: "start_from", branch: "fix" }), null);
    const sent = model.act({ kind: "start" });
    expect(sent.send).toMatchObject({ kind: "start", params: { base: "fix" } });
  });

  // A correction starts from a commit the screen compared with the stopped run's, and a branch can
  // come back at that very commit.
  it("keeps a correction on the screen until a check finds its commit", () => {
    const model = correction();
    answerTo(model, model.act({ kind: "start_from", branch: "fix" }), null);
    const kept = answerTo(model, model.act({ kind: "start" }), null);
    expect(kept).toEqual({ send: null, focus: null });
    expect(model.notice()?.says).toHaveLength(1);
    const sent = answerTo(model, model.act({ kind: "start" }), "fed9876");
    expect(sent.send).toMatchObject({ kind: "start", params: { base: "fed9876" } });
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
  const NOT_AVAILABLE = { code: "person_loads_from_remote", message: "not here", fix: "" };

  type Plan = NonNullable<PreflightReport["execution"]>;

  /** The model with `workflow` picked and `verdict` on it, whose plan is as `change` leaves it. */
  function on(workflow: string, verdict: Verdict, change: (plan: Plan) => void = () => {}): NewRun {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "pick_workflow", workflow });
    const { send } = model.act({ kind: "take", remedy: { kind: "check_again" } });
    if (send?.kind !== "preflight") throw new Error("it checks again");
    const report = reportOf(send.params, "readiness", verdict);
    if (!report.execution) throw new Error("the report has a plan");
    change(report.execution);
    model.checked(send.question, report);
    return model;
  }

  /** The step or the runner at `at`, which the script has. */
  function had<T>(all: readonly T[], at: number): T {
    const one = all[at];
    if (one === undefined) throw new Error(`the script has no ${at}`);
    return one;
  }

  function stepsOf(model: NewRun): ReadonlyArray<StepModels> {
    const picker = model.modelPicker();
    if (picker?.kind !== "steps") throw new Error("the workflow has several steps");
    return picker.steps;
  }

  const blocked = (rows: ReadonlyArray<ModelRow>) =>
    rows.filter((row) => row.note?.kind === "cannot_launch").map((row) => row.runner);

  const AFTER = "Falls back to opus · high, then gpt-6.2-sol · medium";

  // A launch that is refused ends there, and no other model is tried.
  it("say what takes over from them, unless they cannot launch", () => {
    const details = (verdict: Verdict) => {
      const picker = on("tidy", verdict).modelPicker();
      return picker?.kind === "step" && picker.rows.map((row) => row.detail);
    };
    const others = ["builder · Codex", "reviewer · Claude Code"];
    expect(details({})).toEqual([...others, `reviewer-alt · Antigravity. ${AFTER}`]);
    const cannot_launch = { "reviewer-alt": { run: NOT_AVAILABLE } };
    expect(details({ cannot_launch })).toEqual([...others, "reviewer-alt · Antigravity"]);
  });

  it.each([
    ["provider_binary_not_found", "Not installed"],
    ["policy_provider_denied", "Not available"],
    ["fallback_cannot_launch", "Fallback not available"],
  ])("that cannot launch say why in full: %s", (code, words) => {
    const stop = { code, message: "its program is not on `PATH`", fix: "" };
    const picker = on("tidy", { cannot_launch: { builder: { run: stop } } }).modelPicker();
    expect(picker?.kind === "step" && picker.rows[0]?.note).toEqual({
      kind: "cannot_launch",
      words,
      why: "Its program is not on `PATH`.",
    });
  });

  // The control of a step has room for its model alone.
  it.each<[string, Verdict, string]>([
    ["what takes over from it", {}, AFTER],
    [
      "that its provider ran out of quota",
      { ran_out: { "reviewer-alt": "It ran out" } },
      `Quota warning. ${AFTER}`,
    ],
    [
      "that it cannot launch",
      { cannot_launch: { "reviewer-alt": { run: NOT_AVAILABLE } } },
      "Not available",
    ],
  ])("say under their step %s", (_, verdict, words) => {
    const model = on("release", {});
    const { send } = model.act({ kind: "pick_model", step: "notes", runner: "reviewer-alt" });
    if (send?.kind !== "preflight") throw new Error("the pick asks about the workflow");
    model.checked(send.question, reportOf(send.params, "readiness", verdict));
    expect(stepsOf(model).map((step) => step.models.words)).toEqual([words, ""]);
  });

  it("go by their provider and effort while nobody named them", () => {
    const model = on("tidy", {}, ({ choices }) => {
      choices[0] = { ...had(choices, 0), model: null, effort: null };
      choices[1] = { ...had(choices, 1), model: null, effort: "low" };
    });
    const picker = model.modelPicker();
    expect(picker?.kind === "step" && picker.rows.map((row) => row.label)).toEqual([
      "Codex default",
      "Claude Code default · low",
      "gemini-4-neon",
    ]);
  });

  // A list that opens from a control has no room for the detail of a row.
  it("say in a short list their mark and what tells them from the rest", () => {
    const row = (runner: string, label: string, note: ModelNote | null = null, picked = false) => ({
      runner,
      label,
      detail: "",
      note,
      picked,
    });
    const ranOut: ModelNote = { kind: "ran_out", words: "Quota warning", why: "It ran out." };
    const byDefault: ModelNote = { kind: "default", words: "Default", why: null };
    const names = (rows: ReadonlyArray<ModelRow>) => rows.map((each) => nameAmong(each, rows));
    const rows = [
      row("builder", "gpt-6.2-sol"),
      row("reviewer", "opus", ranOut),
      row("triage", "haiku", byDefault),
      row("fixer", "gpt-6.2-sol", ranOut),
    ];
    expect(names(rows)).toEqual([
      "gpt-6.2-sol · builder",
      "opus · Quota warning",
      "haiku",
      "gpt-6.2-sol · fixer · Quota warning",
    ]);
    const inForce = rows.map((each) => ({ ...each, picked: each.runner === "fixer" }));
    expect(names(inForce)[3]).toBe("gpt-6.2-sol");
  });

  it("say once what a provider refused, however many steps use them", () => {
    const ranOut = { reviewer: "Claude Code ran out", builder: "Codex ran out" };
    expect(on("release", { ran_out: ranOut }).warnings()).toEqual(["Claude Code ran out"]);
  });

  it("are marked in the steps they cannot launch in, and for all steps when it is all", () => {
    const cannot_launch = {
      builder: { run: NOT_AVAILABLE },
      reviewer: { person: NOT_AVAILABLE },
      "reviewer-alt": { run: NOT_AVAILABLE, person: NOT_AVAILABLE },
    };
    const model = on("release", { cannot_launch });
    const rows = stepsOf(model).map(({ models }) => (models.kind === "open" ? models.rows : []));
    expect(rows.map(blocked)).toEqual([
      ["builder", "reviewer-alt"],
      ["reviewer", "reviewer-alt"],
    ]);
    const picker = model.modelPicker();
    expect(picker?.kind === "steps" && blocked(picker.all)).toEqual(["reviewer-alt"]);
  });

  // A pick for all steps leaves the ones that cannot have it as they are, and says so first.
  it("say for all steps which ones a pick leaves as they are", () => {
    const cannot_launch = {
      builder: { run: NOT_AVAILABLE },
      reviewer: { person: NOT_AVAILABLE },
    };
    const model = on("release", { cannot_launch });
    const picker = model.modelPicker();
    if (picker?.kind !== "steps") throw new Error("the workflow has several steps");
    const note = (step: string): ModelNote => ({
      kind: "some_steps",
      words: "Not in every step",
      why: `Not here. \`${step}\` keeps its model.`,
    });
    expect(picker.all.map((row) => row.note)).toEqual([
      null,
      note("notes"),
      note("publish/announce"),
      null,
    ]);
    expect(picker.all.map((row) => nameAmong(row, picker.all))).toContain(
      "gpt-6.2-sol · medium · Not in every step",
    );
    model.act({ kind: "pick_model", step: null, runner: "builder" });
    expect(stepsOf(model).map(({ models }) => models.kind === "open" && models.changed)).toEqual([
      false,
      true,
    ]);
  });

  it("count for all steps the ones a pick leaves as they are when they are several", () => {
    const cannot_launch = { builder: { run: NOT_AVAILABLE } };
    const model = on("release", { cannot_launch }, ({ steps }) => {
      steps.push({ ...had(steps, 0), path: "index" });
    });
    const picker = model.modelPicker();
    expect(picker?.kind === "steps" && picker.all[1]?.note?.why).toBe(
      "Not here. 2 steps keep their models.",
    );
  });

  // A locked step has no list to open, so what a list would say of its models stands under it.
  it("say under a locked step what a person should know of each of them", () => {
    const ran_out = { reviewer: "It ran out", "reviewer-alt": "It ran out" };
    const cannot_launch = { "reviewer-alt": { run: NOT_AVAILABLE } };
    const design = "opus · high and gemini-4-neon, by design of this step.";
    const words = (verdict: Verdict) => stepsOf(on("acme/build", verdict))[2]?.models.words;
    expect(words({})).toBe(`${design} gemini-4-neon: ${AFTER}`);
    expect(words({ ran_out })).toBe(
      `${design} opus · high: Quota warning. gemini-4-neon: Quota warning. ${AFTER}`,
    );
    expect(words({ cannot_launch })).toBe(`${design} gemini-4-neon: Not available`);
  });

  // A model picked there starts the run. A step locked on one takes no pick.
  it("name the runner nobody declared in its step and take a model in its place", () => {
    const lacks = (runner: string): Verdict => ({
      issues: [{ kind: { code: "missing_runners", runners: [runner] }, message: "no", fix: "" }],
      not_declared: [runner],
    });
    const model = on("release", lacks("reviewer"));
    const reads = () =>
      stepsOf(model).map(({ models }) => [
        models.kind === "open" && models.rows.find((row) => row.picked)?.label,
        models.words,
      ]);
    const lacking = ["reviewer", "Not declared"];
    expect(reads()).toEqual([lacking, lacking]);
    model.act({ kind: "pick_model", step: "notes", runner: "reviewer" });
    expect(reads(), "it cannot be picked").toEqual([lacking, lacking]);
    const [notes] = stepsOf(model);
    expect(notes?.models.kind === "open" && notes.models.rows[0]?.note).toEqual({
      kind: "cannot_launch",
      words: "Not declared",
      why: "The configuration declares no runner `reviewer`.",
    });
    model.act({ kind: "pick_model", step: "notes", runner: "builder" });
    expect(reads()).toEqual([["gpt-6.2-sol · medium", ""], lacking]);

    const locked = on("acme/build", lacks("reviewer-alt"));
    expect(stepsOf(locked)[2]?.models.words).toBe(
      "opus · high and reviewer-alt, by design of this step. reviewer-alt: Not declared",
    );
    expect(locked.notice()?.waysOut).toEqual([]);
  });

  // Two runners of one model read the same, so each says its name.
  it("tell apart under a locked step two runners of one model", () => {
    const model = on("acme/build", {}, ({ choices }) => {
      const { model: name, effort } = had(choices, 1);
      choices[2] = { ...had(choices, 2), model: name ?? null, effort: effort ?? null };
    });
    const [one, other] = ["opus · high · reviewer", "opus · high · reviewer-alt"];
    expect(stepsOf(model)[2]?.models.words).toBe(
      `${one} and ${other}, by design of this step. ${other}: ${AFTER}`,
    );
  });

  it.each([
    ["reviewer", "opus · high", "This step keeps its own model."],
    ["reviewer-alt", "gemini-4-neon", `This step keeps its own model. ${AFTER}`],
  ])("say why a step locked on one keeps it: %s", (runner, label, words) => {
    const model = on("acme/build", {}, ({ steps }) => {
      const locked = "This step keeps its own model.";
      steps[2] = { ...had(steps, 2), runners: [runner], locked };
    });
    expect(stepsOf(model)[2]?.models).toEqual({ kind: "locked", label, words });
  });

  // The control of the step reads the model alone, and a list tells the two apart by their runner.
  it("say under their step the runner in force while another has the same model", () => {
    const model = on("release", {}, ({ choices }) => {
      choices.push({ ...had(choices, 0), name: "fixer" });
    });
    model.act({ kind: "pick_model", step: "notes", runner: "builder" });
    expect(stepsOf(model).map((step) => step.models.words)).toEqual(["builder · Codex", ""]);
  });
});

describe("asking at every gate", () => {
  // No report lists the gates of a called workflow, and an agent of its own may settle them. The
  // route folds that call with the steps that wait on the same one.
  it.each([false, true])("is on offer where a called workflow has agents, folded: %s", (folded) => {
    const model = opened(NewRun.of(TARGET));
    const { send } = model.act({ kind: "pick_workflow", workflow: "release" });
    if (send?.kind !== "preflight") throw new Error("the pick asks about the workflow");
    const report = reportOf(send.params, "readiness", {});
    const call = report.outline?.stops[1];
    expect(call?.kind).toBe("call");
    if (call && folded) call.kind = "undecided";
    model.checked(send.question, report);
    const pill = model.pills().find((each) => each.kind === "decisions");
    expect(pill).toMatchObject({ label: "Asks when needed", state: "default" });
  });

  it("is on offer for a run too long to list, since the rest may call one", () => {
    const model = opened(NewRun.of(TARGET));
    const { send } = model.act({ kind: "pick_workflow", workflow: "tidy" });
    if (send?.kind !== "preflight") throw new Error("the pick asks about the workflow");
    model.checked(send.question, reportOf(send.params, "readiness", { truncated: true }));
    const pill = model.pills().find((each) => each.kind === "decisions");
    expect(pill).toMatchObject({ label: "Asks when needed", state: "default" });
  });
});

describe("a gateway that does not answer", () => {
  // It stops the models behind it alone, as a program that is not installed does.
  it("offers another model and to check again", () => {
    const model = opened(NewRun.of(TARGET));
    const { send } = model.act({ kind: "pick_workflow", workflow: "tidy" });
    if (send?.kind !== "preflight") throw new Error("the pick asks about the workflow");
    const stop = { code: "gateway_unavailable", message: "nothing answers", fix: "start it" };
    const issue = { ...stop, kind: { code: "gateway_unavailable", provider: "claude" } } as const;
    const verdict: Verdict = { issues: [issue], cannot_launch: { reviewer: { run: stop } } };
    model.checked(send.question, reportOf(send.params, "readiness", verdict));
    expect(model.notice()?.says).toEqual([{ lead: "Nothing answers.", text: "Start it." }]);
    expect(model.notice()?.waysOut.map(wayOutLabel)).toEqual([
      "Use gpt-6.2-sol · medium",
      "Check again",
    ]);
  });
});

describe("what the daemon answers", () => {
  it("paints an error with no report in its own words until the request changes", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    const failed = model.startFailed({ fix: "the daemon is shutting down" });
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
  ])("reads %s as a sentence that keeps a name of the code as it is", (fix, said) => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    model.startFailed({ fix });
    expect(model.notice()?.says).toEqual([{ lead: said, text: "" }]);
  });

  it("drops what the last start failed with when it is asked to check again", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    model.act({ kind: "start" });
    model.startFailed({ fix: "the daemon is in maintenance" });
    expect(model.notice()).not.toBeNull();
    const again = model.act({ kind: "take", remedy: { kind: "check_again" } });
    expect(again.send?.kind).toBe("preflight");
    expect(model.notice()).toBeNull();
  });

  it("asks again on the way back when a refusal landed with nobody on the screen", () => {
    const model = opened(NewRun.of(TARGET));
    model.act({ kind: "type", field: TEXT, text: "Fix it" });
    const start = model.act({ kind: "start" });
    if (start.send?.kind !== "start") {
      throw new Error("nothing was started");
    }
    model.act({ kind: "leave" });
    model.startFailed(refusalOf(start.send.params, { issues: [NO_COMMIT] }));
    expect(model.act({ kind: "open" }).send?.kind).toBe("preflight");
  });

  // A person who writes before the list arrives has seen no workflow, so no press starts one for
  // them. A correction knows its own.
  it("starts nothing before the workflows are listed", () => {
    const model = NewRun.of(TARGET);
    model.act({ kind: "open" });
    model.act({ kind: "type", field: TEXT, text: "Round refunds" });
    expect(model.awaitsWorkflows()).toBe(true);
    expect(model.act({ kind: "start" })).toEqual({ send: null, focus: null });
    model.workflowsListed(scriptSummaries());
    expect(model.awaitsWorkflows()).toBe(false);
    expect(model.act({ kind: "start" }).send?.kind).toBe("start");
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
    expect(model.act({ kind: "leave_field" }).send).toBeNull();
    if (first.send?.kind !== "preflight") throw new Error("opening asks");
    const silent = model.checkFailed(first.send.question, { fix: "the daemon is shutting down" });
    expect(silent).toEqual({ send: null, focus: null });
    expect(model.notice()).toBeNull();
    expect(model.act({ kind: "leave_field" }).send?.kind).toBe("preflight");
  });
});
