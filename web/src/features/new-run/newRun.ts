// What a New run screen holds, sends and says: the state machine the web paints, with no RPC, no
// clock, no painting and no key names.
//
// `NewRun` in `crates/render/src/new_run.rs` is its twin, which the terminal and the desktop
// paint. `crates/testkit/data/new_run_script.json` is the script that proves both: a rule every
// screen shares is a case there, and a change to one twin is a change to the other.
//
// One `NewRun` is one project's screen. What a person does goes in through `act`, what the daemon
// answers through one method per answer, and a `Reaction` comes out: the call to send and where
// the focus goes. Everything the screen paints is read from the other methods, already in words.
//
// The daemon is the only judge of a request. The model asks `run.preflight` about what it holds
// so a person sees early what the run does and what stops it, and never waits for that answer:
// a start sends `run.start` at once, and a refusal repaints the screen. A start kept back until a
// check agrees loses the tap that also leaves the text field.
//
// A correction is the exception. The daemon starts one from any commit, the one that failed
// included, so its start asks first and goes out on the answer. The press is kept meanwhile.
//
// A run that follows another one starts where the daemon says: from the change the earlier one
// leaves, or from the project's branch once that has it. The screen names that change only when a
// report did, and the start after a finished run names no commit, so one that merged since the
// last report counts.
//
// A pick is held only where it differs from what the workflow or the project says, so no request
// carries a default and applying the default stays the daemon's. What is painted is derived from
// what is held and from the last report. An issue of that report is painted while the part of the
// request it judged stands as it was, so taking a way out clears its words before the next report
// arrives.

import type { ProjectChoice } from "../../components/projectChoices";
import { shortRunId } from "../../lib/format";
import {
  type EarlyAnswer,
  type EarlyDecision,
  type ExecutionPlan,
  type ExecutionRunner,
  type ExecutionStep,
  type LaunchIssueView,
  PREFLIGHT_REFUSAL_RULE,
  type PreflightIssue,
  type PreflightIssueKind,
  type PreflightReport,
  type ProjectView,
  type RemediationAction,
  type RunOutline,
  type RunPreflightParams,
  type RunRequest,
  type RunStartParams,
  type RunView,
  type WorkflowInputView,
  type WorkflowSummaryView,
} from "../../protocol/generated";

/** The label that opens what the summary leaves out, and the one that closes it. */
export const DETAILS = "Details";
export const HIDE_DETAILS = "Hide details";
/** The heading over `recentRuns`. */
export const RECENT_RUNS = "Start from a recent run";
/** What the workflow picker says when the search leaves no row. */
export const NO_WORKFLOW_MATCHES = "No workflow matches.";
/** The last line of the model picker. */
export const MODELS_SCOPE = "Applies to this run only.";
/** What a picker of several steps shows for all of them while their models differ. */
export const CHOSEN_BY_STEP = "Chosen by step";
/** The heading over the gates a person can answer before the start. */
export const DECIDE_EARLY = "Decide now, if you already know";
export const INCLUDE_UNCOMMITTED = "Include uncommitted changes";

const ASK_ME = "Ask me";

/** What the daemon calls the directory it was started in. */
const DAEMON_PROJECT = "default";

/**
 * An answer names itself on the pill only under this many characters: a longer one makes the pill
 * wrap on a phone.
 */
const NAMED_ANSWER_CHARS = 24;

/** Three runs read at a glance under the box and keep the screen on one page. */
const RECENT_RUNS_SHOWN = 3;

/** The project and the workspace every request of a screen names, when it names one. */
export interface Target {
  readonly project: string | null;
  readonly workspace: string | null;
}

/**
 * What a New run screen writes into: the text, or one declared input. The text is the one text of
 * the run, whatever the workflow uses it for: every input bound to the request reads it.
 */
export type Field = { readonly kind: "text" } | { readonly kind: "input"; readonly name: string };

export const TEXT: Field = { kind: "text" };

/** What a person does on the screen. */
export type Action =
  /** Comes to the screen, the first time or again. */
  | { readonly kind: "open" }
  /** Goes elsewhere. The screen keeps what it holds. */
  | { readonly kind: "leave" }
  /** Makes a field's text `text` and stays in the field. */
  | { readonly kind: "type"; readonly field: Field; readonly text: string }
  /** Leaves the field typed into. */
  | { readonly kind: "leave_field" }
  /** Takes the offer to write a text the workflow does not ask for. */
  | { readonly kind: "open_text" }
  /** Picks `value` for an input offered as a choice or a checkbox. */
  | { readonly kind: "choose"; readonly input: string; readonly value: string }
  | { readonly kind: "pick_workflow"; readonly workflow: string }
  | { readonly kind: "pick_recent"; readonly run: RecentRun }
  /**
   * Picks `runner` for `step`, or for every step a request may pick for when it names none.
   * `null` is the workflow's own runner.
   */
  | { readonly kind: "pick_model"; readonly step: string | null; readonly runner: string | null }
  /** Answers `gate` before the run reaches it, or takes the answer back. */
  | { readonly kind: "decide"; readonly gate: string; readonly answer: string | null }
  | { readonly kind: "ask_at_every_gate"; readonly on: boolean }
  | { readonly kind: "start_from"; readonly branch: string }
  | { readonly kind: "include_uncommitted"; readonly on: boolean }
  | { readonly kind: "start" }
  | { readonly kind: "take"; readonly remedy: Remedy };

/** What a step asks of the screen that made it: the call to send and where the focus goes. */
export interface Reaction {
  readonly send: Call | null;
  readonly focus: Focus | null;
}

/** A call for the daemon. */
export type Call =
  /** Its answer goes back with its question, to `checked` or `checkFailed`. */
  | {
      readonly kind: "preflight";
      readonly question: Question;
      readonly params: RunPreflightParams;
    }
  /** Its answer goes to `started` or `startFailed`. */
  | { readonly kind: "start"; readonly params: RunStartParams };

/**
 * Which `run.preflight` of a `NewRun` an answer is for. Not the request that call carries: a
 * person can ask the same one twice, and only the last answer counts.
 */
export type Question = number;

/** Where the focus goes. */
export type Focus =
  /** A field of the box, or one of `options`, whose picker the screen opens. */
  | { readonly kind: "field"; readonly field: Field }
  /** One of the ways out of the notice. */
  | { readonly kind: "way_out"; readonly wayOut: WayOut };

/** What a person can do about what stops the start. */
export type WayOut =
  /** Settled on this screen, by a `take`. */
  | { readonly at: "here"; readonly remedy: Remedy }
  /** Settled in another place, where the screen takes the person. */
  | { readonly at: "elsewhere"; readonly action: RemediationAction };

/** A way out this model takes itself. */
export type Remedy =
  /** Sends the start the daemon answered with an error once more. */
  | { readonly kind: "try_again" }
  /** Gives `runner` to every step whose own cannot launch. `model` is what people call it. */
  | { readonly kind: "use_model"; readonly runner: string; readonly model: string }
  /** Asks the same question once more, for what changed outside the screen. */
  | { readonly kind: "check_again" }
  /** Starts a correction from the commit the stopped run started from. */
  | { readonly kind: "repeat_commit" }
  /** Drops every model, answer and asking rule picked for the workflow. */
  | { readonly kind: "clear_models_and_decisions" };

/** The label of a way out. */
export function wayOutLabel(wayOut: WayOut): string {
  if (wayOut.at === "here") {
    switch (wayOut.remedy.kind) {
      case "try_again":
        return "Try again";
      case "use_model":
        return `Use ${wayOut.remedy.model}`;
      case "check_again":
        return "Check again";
      case "repeat_commit":
        return "Repeat on the same commit";
      case "clear_models_and_decisions":
        return "Clear models and decisions";
    }
  }
  switch (wayOut.action.kind) {
    case "init_project":
      return "Initialize project config";
    case "edit_config":
      return `Open ${capital(wayOut.action.scope)} Settings`;
    case "check_providers":
      return "Open Providers";
    case "run_migrate":
      return "Open Migration panel";
    case "inspect_workflow":
      return "Open Workflow Studio";
  }
}

/** What the daemon answered instead of what it was asked for. */
export interface DaemonError {
  readonly rule?: string | undefined;
  readonly fix: string;
  readonly data?: unknown;
}

/** A run's request and workflow, to start another like it. */
export interface RecentRun {
  readonly request: string;
  readonly workflow: string;
}

/** What the screen starts. */
type Subject =
  /** A run of the workflow picked, or of the first offered. */
  { readonly kind: "draft"; picked: string | null } | Followed;

/** The earlier run this one follows. Its workflow is the one the screen starts. */
interface Followed {
  readonly kind: "next";
  readonly run: string;
  readonly workflow: string;
  /**
   * The commit it started from, when it stopped: this one corrects it, from another commit. `null`
   * for a run that finished.
   */
  readonly stoppedAt: string | null;
  /** The branch it delivered to, when it names one. */
  readonly branch: string | null;
  /**
   * The run whose change one that names no branch starts from, unless the project's branch has it:
   * the followed one, or the one it started from when it made none.
   */
  includes: string | null;
  /**
   * Whether the last report says `includes`. Until one does, and when the change is gone, it is
   * what the earlier run's own record says.
   */
  told: boolean;
  /** The repository it worked in, when its record says so. */
  readonly repository: string | null;
  readonly idempotencyKey: string;
}

/** What a person set for one workflow, never a default. */
interface Setup {
  /** Only what `heldText` returns. */
  readonly inputs: Map<string, string>;
  /** By the step's path. */
  readonly runners: Map<string, string>;
  readonly answers: Map<string, string>;
  /** Asking at every gate hides the answers and sends none, and keeps them for when it is off. */
  asksAtEveryGate: boolean;
}

/** The last question sent. */
interface Asked {
  readonly question: Question;
  readonly run: RunRequest;
  /** Sent by the `check_again` remedy. */
  readonly again: boolean;
}

/** What the daemon last said, and the request it said it of. */
interface Answer {
  readonly run: RunRequest;
  readonly report: PreflightReport;
  /** The issues the report before it also had, when the person asked to check again. */
  readonly confirmed: ReadonlyArray<PreflightIssue>;
}

/** Where the last start stands. */
type Start =
  /** None is in flight, and nothing the screen paints is about the last one. */
  | { readonly kind: "ready" }
  /** A correction asked which commit it starts from, and goes out on the answer. */
  | { readonly kind: "asking"; readonly run: RunRequest }
  /** The request as the screen holds it. The one sent can name a commit where this has a branch. */
  | { readonly kind: "in_flight"; readonly run: RunRequest }
  /** It was not sent: this field needs a value. */
  | { readonly kind: "unfilled"; readonly field: Field }
  /** The daemon answered it with an error that carries no report. */
  | { readonly kind: "failed"; readonly run: RunRequest; readonly error: DaemonError };

const NOTHING: Reaction = { send: null, focus: null };

/**
 * The state of one New run screen. The web keeps one per project and workspace, and a separate one
 * for each run it follows, so neither writes into the other.
 */
export class NewRun {
  private project: ProjectView | null = null;
  private workflows: ReadonlyArray<WorkflowSummaryView> | null = null;
  private recent: ReadonlyArray<RecentRun> = [];

  /** The branch or the commit the run starts from. `null` is the project's own branch. */
  private startsFrom: string | null = null;
  private uncommitted = false;
  /** By workflow, so picking another and coming back finds it as it was. */
  private readonly setups = new Map<string, Setup>();
  /** The text of the field the person is in, as they typed it. */
  private typing: { readonly field: Field; readonly text: string } | null = null;
  /** Whether the person took the offer to write a text nothing asks for. */
  private textOpen = false;

  private open = false;
  private questions = 0;
  private asked: Asked | null = null;
  private answer: Answer | null = null;
  private start: Start = { kind: "ready" };

  private constructor(
    private readonly target: Target,
    private readonly subject: Subject,
    /** Trimmed, and one across workflows. */
    private text: string,
  ) {}

  /** The screen of `target` with nothing picked. */
  static of(target: Target): NewRun {
    return new NewRun(target, { kind: "draft", picked: null }, "");
  }

  /**
   * The screen that follows `earlier`: a correction of a run that stopped, which starts from its
   * request, or the next request after one that finished. Every start it sends carries
   * `idempotencyKey`, so a retry cannot start two runs.
   */
  static following(target: Target, earlier: RunView, idempotencyKey: string): NewRun {
    const finished = earlier.status === "finished";
    const delivered = finished && earlier.outcome !== "no_changes";
    const followed: Followed = {
      kind: "next",
      run: earlier.id,
      workflow: earlier.workflow,
      stoppedAt: finished ? null : earlier.base_sha,
      branch: earlier.branch ?? null,
      includes: delivered ? earlier.id : (earlier.follows?.includes ?? null),
      told: false,
      repository: earlier.target?.repository_id ?? null,
      idempotencyKey,
    };
    return new NewRun(target, followed, finished ? "" : (earlier.request ?? "").trim());
  }

  // What a person does.

  /**
   * Takes one step of a person. While a start is in flight a step changes nothing held, so the
   * answer that lands is about what the screen shows.
   */
  act(action: Action): Reaction {
    if (action.kind === "open") {
      this.open = true;
    } else if (action.kind === "leave") {
      this.open = false;
    }
    if (this.isStarting()) {
      return NOTHING;
    }
    if (action.kind !== "type") {
      this.holdTyped();
    }
    let focus: Focus | null = null;
    switch (action.kind) {
      case "type":
        this.typeText(action.field, action.text);
        return NOTHING;
      case "start":
        return this.sendStart();
      case "take":
        return this.take(action.remedy);
      case "open":
        focus = this.firstToWrite();
        break;
      case "leave":
        // Nobody waits for the last answer, and coming back asks again: what stopped the start
        // may be repaired in the place the person went to.
        this.asked = null;
        break;
      case "leave_field":
        break;
      case "open_text":
        this.textOpen = true;
        focus = this.firstToWrite();
        break;
      case "choose":
        this.hold({ kind: "input", name: action.input }, action.value);
        break;
      case "pick_workflow":
        focus = this.pickWorkflow(action.workflow);
        break;
      case "pick_recent":
        this.text = action.run.request;
        focus = this.pickWorkflow(action.run.workflow);
        break;
      case "pick_model":
        this.pickModel(action.step, action.runner);
        break;
      case "decide":
        this.decide(action.gate, action.answer);
        break;
      case "ask_at_every_gate": {
        const setup = this.setupToChange();
        if (setup) {
          setup.asksAtEveryGate = action.on;
        }
        break;
      }
      case "start_from":
        this.startsFrom = this.startsUnaskedFrom() === action.branch ? null : action.branch;
        break;
      case "include_uncommitted":
        this.uncommitted = action.on;
        break;
    }
    return { send: this.ask(), focus };
  }

  private typeText(field: Field, text: string): void {
    if (this.typing && !sameField(this.typing.field, field)) {
      this.holdTyped();
    }
    this.typing = { field, text };
  }

  private holdTyped(): void {
    const typed = this.typing;
    this.typing = null;
    if (typed) {
      this.hold(typed.field, typed.text);
    }
  }

  private hold(field: Field, text: string): void {
    if (field.kind === "text") {
      this.text = text.trim();
      return;
    }
    const input = this.input(field.name);
    const setup = input ? this.setupToChange() : null;
    if (!input || !setup) {
      return;
    }
    const held = heldText(input, text);
    if (held === null) {
      setup.inputs.delete(field.name);
    } else {
      setup.inputs.set(field.name, held);
    }
  }

  private pickWorkflow(name: string): Focus | null {
    if (this.subject.kind !== "draft" || !this.offers(name)) {
      return null;
    }
    this.subject.picked = name;
    this.start = { kind: "ready" };
    this.textOpen = false;
    return this.firstToWrite();
  }

  private pickModel(step: string | null, runner: string | null): void {
    const paths = this.steps()
      .map((at) => at.path)
      .filter((path) => step === null || path === step);
    this.giveRunner(paths, runner);
  }

  /**
   * Gives `runner` to each step at `paths` a request may pick for, or its own back when it is
   * `null`. A step the runner cannot launch in keeps what it has.
   */
  private giveRunner(paths: ReadonlyArray<string>, runner: string | null): void {
    const choice = runner === null ? null : this.choice(runner);
    const setup = this.setupToChange();
    if (!setup || (runner !== null && !choice)) {
      return;
    }
    for (const step of this.openSteps()) {
      if (!paths.includes(step.path) || (choice && cannotLaunchIn(choice, step))) {
        continue;
      }
      if (runner === null || same(ownRunners(step), [runner])) {
        setup.runners.delete(step.path);
      } else {
        setup.runners.set(step.path, runner);
      }
    }
  }

  private decide(gate: string, answer: string | null): void {
    const offered = this.decisions().some(
      (decision) =>
        decision.gate === gate &&
        (answer === null || decision.answers.some((given) => given.id === answer)),
    );
    const setup = offered ? this.setupToChange() : null;
    if (!setup || setup.asksAtEveryGate) {
      return;
    }
    if (answer === null) {
      setup.answers.delete(gate);
    } else {
      setup.answers.set(gate, answer);
    }
  }

  private take(remedy: Remedy): Reaction {
    switch (remedy.kind) {
      case "try_again":
        return this.sendStart();
      case "check_again": {
        // What changed outside may be what failed the last start too.
        if (this.start.kind === "failed") {
          this.start = { kind: "ready" };
        }
        const run = this.request();
        return { send: run && this.question(run, true), focus: null };
      }
      case "use_model":
        this.giveRunner(
          this.blockedSteps().map((step) => step.path),
          remedy.runner,
        );
        break;
      case "repeat_commit":
        this.startsFrom = this.baseOfTheStoppedRun() ?? this.startsFrom;
        return this.sendStart();
      case "clear_models_and_decisions": {
        const setup = this.setupToChange();
        if (setup) {
          setup.runners.clear();
          setup.answers.clear();
          setup.asksAtEveryGate = false;
        }
        break;
      }
    }
    return { send: this.ask(), focus: this.firstToWrite() };
  }

  /**
   * Sends the start, or says why there is nothing to send yet. A correction asks first: only an
   * answer says whether its commit holds the fix, and an earlier one may be old.
   */
  private sendStart(): Reaction {
    const run = this.request();
    if (!run) {
      return { send: null, focus: this.firstWayOut() };
    }
    if (!this.firstUnfilled() && this.stoppedCommit() !== null) {
      this.start = { kind: "asking", run };
      return { send: this.question(run, false), focus: null };
    }
    return this.startOrStop(run);
  }

  /**
   * Sends the start of `run`, unless what the screen knows stops it. A start that stops here
   * leaves the field the person was in, so it asks about a text it took from it.
   */
  private startOrStop(run: RunRequest): Reaction {
    this.start = { kind: "ready" };
    const unfilled = this.firstUnfilled();
    if (unfilled) {
      this.start = { kind: "unfilled", field: unfilled };
      return { send: this.ask(), focus: { kind: "field", field: unfilled } };
    }
    if (this.followsElsewhere()) {
      const wayOut: WayOut = { at: "here", remedy: { kind: "check_again" } };
      return { send: this.ask(), focus: { kind: "way_out", wayOut } };
    }
    if (this.startsFromTheStoppedCommit()) {
      const wayOut: WayOut = { at: "here", remedy: { kind: "repeat_commit" } };
      return { send: this.ask(), focus: { kind: "way_out", wayOut } };
    }
    if (this.startsFromNoCommit()) {
      return { send: this.ask(), focus: null };
    }
    this.start = { kind: "in_flight", run };
    const earlier = this.followed();
    const follows = earlier
      ? { follows: earlier.run, idempotency_key: earlier.idempotencyKey }
      : {};
    // The branch can move before the daemon has the start, so a correction names the commit it
    // checked.
    const base = this.stoppedCommit() === null ? run.base : this.lastAnswer()?.report.base_sha;
    return {
      send: { kind: "start", params: { ...run, ...follows, base, return_after_commit: true } },
      focus: null,
    };
  }

  // What the daemon answers.

  /** The project the screen starts runs in, from `project.get`. */
  projectRead(project: ProjectView): void {
    this.project = project;
  }

  /**
   * The workflows on offer, from `workflow.list`. A list that still offers the workflow on screen
   * keeps it there, whatever its order.
   */
  workflowsListed(workflows: ReadonlyArray<WorkflowSummaryView>): Reaction {
    const onScreen = this.workflow();
    const stays = workflows.some((workflow) => workflow.name === onScreen);
    if (!stays && !this.isStarting()) {
      this.holdTyped();
    }
    this.workflows = workflows;
    if (stays && this.subject.kind === "draft") {
      this.subject.picked = onScreen;
    }
    if (this.isStarting()) {
      return NOTHING;
    }
    const moved = this.open && this.workflow() !== onScreen;
    return { send: this.ask(), focus: moved ? this.firstToWrite() : null };
  }

  /** The project's runs, from `run.list`, in any order. */
  runsListed(runs: ReadonlyArray<RunView>): void {
    const recent: RecentRun[] = [];
    for (const run of runs.toSorted((a, b) => (a.id < b.id ? 1 : -1))) {
      const one: RecentRun = { request: (run.request ?? "").trim(), workflow: run.workflow };
      if (one.request && !recent.some((other) => same(other, one))) {
        recent.push(one);
      }
    }
    this.recent = recent;
  }

  /** The report that answers `question`. One that answers an older question changes nothing. */
  checked(question: Question, report: PreflightReport): Reaction {
    const asked = this.asked;
    if (asked?.question !== question) {
      return NOTHING;
    }
    const before = asked.again ? (this.answer?.report.issues ?? []) : [];
    const confirmed = before.filter((issue) => report.issues.some((other) => same(other, issue)));
    this.learnWhereItStarts(asked.run, report);
    this.answer = { run: asked.run, report, confirmed };
    return this.start.kind === "asking" ? this.startOrStop(this.start.run) : NOTHING;
  }

  /**
   * `question` got an error and no report. The screen says it only of a start that waited for the
   * answer. Any other start needs no report and says its own errors, and the next step asks again.
   */
  checkFailed(question: Question, error: DaemonError): Reaction {
    if (this.asked?.question !== question) {
      return NOTHING;
    }
    this.asked = null;
    if (this.start.kind !== "asking") {
      return NOTHING;
    }
    this.start = { kind: "failed", run: this.start.run, error };
    return { send: null, focus: this.firstWayOut() };
  }

  /**
   * The run exists: the screen gives way to it and forgets what the run took. The other workflows
   * keep their setup.
   */
  started(): void {
    if (this.start.kind !== "in_flight") {
      return;
    }
    this.setups.delete(this.start.run.workflow);
    this.start = { kind: "ready" };
    this.text = "";
    this.textOpen = false;
    this.startsFrom = null;
    this.uncommitted = false;
    this.asked = null;
    this.open = false;
    if (this.answer) {
      this.answer = { ...this.answer, report: { ...this.answer.report, issues: [] } };
    }
  }

  /**
   * The daemon did not start the run. A refusal carries the report that judged it, which becomes
   * the last answer; any other error is painted in its own words.
   */
  startFailed(error: DaemonError): Reaction {
    if (this.start.kind !== "in_flight") {
      return NOTHING;
    }
    const { run } = this.start;
    const report = refusedReport(error);
    if (!report) {
      this.start = { kind: "failed", run, error };
      return { send: null, focus: this.firstWayOut() };
    }
    this.start = { kind: "ready" };
    // A check still in flight judged less than this refusal: its answer is not waited for.
    // A screen nobody is on takes it as unasked, so coming back asks again.
    const question = this.nextQuestion();
    this.asked = this.open ? { question, run, again: false } : null;
    this.learnWhereItStarts(run, report);
    this.answer = { run, report, confirmed: [] };
    for (const issue of this.issues()) {
      const field = this.fieldNamed(issue);
      if (field) {
        return { send: null, focus: { kind: "field", field } };
      }
    }
    return { send: null, focus: this.firstWayOut() };
  }

  // What it holds and asks.

  /** Whether the person is on the screen. */
  isOpen(): boolean {
    return this.open;
  }

  /** Whether a start is on its way, which holds the screen still. */
  isStarting(): boolean {
    return this.start.kind === "asking" || this.start.kind === "in_flight";
  }

  /** The name of the workflow the screen starts, or `null` while none is offered. */
  workflow(): string | null {
    if (this.subject.kind === "next") {
      return this.subject.workflow;
    }
    const { picked } = this.subject;
    if (picked !== null && this.offers(picked)) {
      return picked;
    }
    return this.workflows?.[0]?.name ?? null;
  }

  /**
   * Whether nobody said yet which workflows there are, so there is none to start. A run that
   * follows another knows its own.
   */
  awaitsWorkflows(): boolean {
    return this.subject.kind === "draft" && this.workflows === null;
  }

  /** The last report about the workflow on screen, for what its details list. */
  report(): PreflightReport | null {
    return this.lastAnswer()?.report ?? null;
  }

  private lastAnswer(): Answer | null {
    const workflow = this.workflow();
    return workflow !== null && this.answer?.run.workflow === workflow ? this.answer : null;
  }

  /** Everything held, as a request. The text still being typed is not in it. */
  private request(): RunRequest | null {
    const workflow = this.workflow();
    if (workflow === null) {
      return null;
    }
    const setup = this.setup() ?? emptySetup();
    const { asksAtEveryGate } = setup;
    const answers = asksAtEveryGate ? new Map<string, string>() : setup.answers;
    return {
      workflow,
      ...(this.target.project ? { project: this.target.project } : {}),
      ...(this.target.workspace ? { workspace: this.target.workspace } : {}),
      ...(this.text ? { request: this.text } : {}),
      ...(setup.inputs.size ? { inputs: byName(setup.inputs) } : {}),
      ...(answers.size ? { gates: byName(answers) } : {}),
      ...(asksAtEveryGate ? { ask_always: true } : {}),
      ...(this.startsFrom !== null ? { base: this.startsFrom } : {}),
      ...(this.uncommitted ? { with_changes: true } : {}),
      ...(setup.runners.size ? { runners: byName(setup.runners) } : {}),
    };
  }

  /** The question about what is held, unless nobody is on the screen or it is the last asked. */
  private ask(): Call | null {
    const run = this.open ? this.request() : null;
    return run && !(this.asked && same(this.asked.run, run)) ? this.question(run, false) : null;
  }

  private question(run: RunRequest, again: boolean): Call {
    const question = this.nextQuestion();
    this.asked = { question, run, again };
    const earlier = this.followed();
    const follows = earlier ? { follows: earlier.run } : {};
    return { kind: "preflight", question, params: { ...run, ...follows, mode: "readiness" } };
  }

  private nextQuestion(): Question {
    this.questions += 1;
    return this.questions;
  }

  private setup(): Setup | null {
    const workflow = this.workflow();
    return (workflow !== null && this.setups.get(workflow)) || null;
  }

  private setupToChange(): Setup | null {
    const workflow = this.workflow();
    if (workflow === null) {
      return null;
    }
    const setup = this.setups.get(workflow) ?? emptySetup();
    this.setups.set(workflow, setup);
    return setup;
  }

  private offers(workflow: string): boolean {
    return this.workflows?.some((offered) => offered.name === workflow) ?? false;
  }

  /**
   * The inputs the workflow declares, or `null` while nothing says them. A report reads the
   * workflow as it is, so its inputs win over a list that may be older.
   */
  private inputs(): ReadonlyArray<WorkflowInputView> | null {
    const reported = this.report()?.inputs;
    if (reported?.length) {
      return reported;
    }
    const listed = this.listed();
    return listed && (listed.inputs ?? []);
  }

  /** The workflow as the list gives it. */
  private listed(): WorkflowSummaryView | null {
    const workflow = this.workflow();
    return this.workflows?.find((summary) => summary.name === workflow) ?? null;
  }

  private input(name: string): WorkflowInputView | null {
    return this.inputs()?.find((input) => input.name === name) ?? null;
  }

  /**
   * The inputs that are not the text, in declaration order: the ones the box asks for when
   * `needed`, else the options.
   */
  private ownInputs(needed: boolean): ReadonlyArray<WorkflowInputView> {
    return (this.inputs() ?? []).filter(
      (input) => !input.is_request && needsValue(input) === needed,
    );
  }

  private takesRequest(): boolean {
    return this.inputs()?.some((input) => input.is_request) ?? true;
  }

  /** What `field` holds, the text still being typed included. */
  private held(field: Field): string | null {
    const typed = this.typed(field);
    if (field.kind === "text") {
      return (typed ?? this.text).trim() || null;
    }
    if (typed === null) {
      return this.setup()?.inputs.get(field.name) ?? null;
    }
    const input = this.input(field.name);
    return input && heldText(input, typed);
  }

  private typed(field: Field): string | null {
    return this.typing && sameField(this.typing.field, field) ? this.typing.text : null;
  }

  /** The first field, in declaration order, that needs a value and holds none. */
  private firstUnfilled(): Field | null {
    for (const input of this.inputs() ?? []) {
      const field = fieldOf(input);
      if (needsValue(input) && this.held(field) === null) {
        return field;
      }
    }
    return null;
  }

  /** Where a person starts writing, when the workflow asks for something or they wrote a text. */
  private firstToWrite(): Focus | null {
    if (this.textBox().kind === "shown") {
      return { kind: "field", field: TEXT };
    }
    const [first] = this.ownInputs(true);
    return first ? { kind: "field", field: fieldOf(first) } : null;
  }

  private firstWayOut(): Focus | null {
    const wayOut = this.notice()?.waysOut[0];
    return wayOut ? { kind: "way_out", wayOut } : null;
  }

  /**
   * The issues of the last report that still speak of what is held: when the part of the request
   * an issue is about changed since, nothing judged the change yet.
   */
  private issues(): ReadonlyArray<PreflightIssue> {
    const answer = this.lastAnswer();
    const run = this.request();
    if (!answer || !run) {
      return [];
    }
    return answer.report.issues.filter((issue) => this.stands(issue, answer.run, run));
  }

  /** Whether `run` holds what `issue` is about as the request `judged` did. */
  private stands(issue: PreflightIssue, judged: RunRequest, run: RunRequest): boolean {
    switch (issue.kind.code) {
      case "input_missing":
      case "input_invalid": {
        const field = this.fieldNamed(issue);
        const was = field?.kind === "text" ? judged.request : judged.inputs?.[issue.kind.input];
        return !field || (was ?? null) === this.held(field);
      }
      case "provider":
      case "policy_denied":
      case "gateway_unavailable":
        return same(judged.runners, run.runners);
      case "override_invalid":
        return same(judged.runners, run.runners) && same(judged.gates, run.gates);
      case "base_ref_invalid":
        return judged.base === run.base;
      case "project_not_initialized":
      case "config_invalid":
      case "missing_runners":
      case "missing_commands":
      case "workflow_not_found":
      case "workflow_invalid":
      case "parallel_runs_cap":
        return true;
    }
  }

  /**
   * The field an input issue names; `null` for any other issue, and for an input the screen has no
   * field for.
   */
  private fieldNamed({ kind }: PreflightIssue): Field | null {
    if (kind.code !== "input_missing" && kind.code !== "input_invalid") {
      return null;
    }
    const input = this.input(kind.input);
    return input && fieldOf(input);
  }

  private followed(): Followed | null {
    return this.subject.kind === "next" ? this.subject : null;
  }

  /**
   * Keeps what `report` says of where a run that follows another one starts, when `run`, the
   * request it judged, left that to the daemon.
   */
  private learnWhereItStarts(run: RunRequest, report: PreflightReport): void {
    const earlier = this.followed();
    if (earlier === null || run.base != null) {
      return;
    }
    earlier.told = report.follows != null;
    if (report.follows != null) {
      earlier.includes = report.follows.includes ?? null;
    }
  }

  /**
   * Where people find the change to start from, unless the project's branch has it: the branch of
   * the followed run, or the run that made it. One that is gone counts, so a person can leave it
   * for a branch.
   */
  private changeToStartFrom(): string | null {
    const earlier = this.followed();
    if (earlier === null || earlier.includes === null) {
      return null;
    }
    const ownBranch = earlier.includes === earlier.run ? earlier.branch : null;
    return ownBranch ?? `run ${shortRunId(earlier.includes)}`;
  }

  /** Where a request that names no branch starts, or `null` while no report says it. */
  private startsUnaskedFrom(): string | null {
    const change = this.changeToStartFrom();
    if (change !== null) {
      return this.lastAnswer() && change;
    }
    return this.project?.base ?? null;
  }

  /** The commit the stopped run this one corrects started from. */
  private baseOfTheStoppedRun(): string | null {
    return this.followed()?.stoppedAt ?? null;
  }

  /** Whether the person chose to start from the commit the stopped run started from. */
  private repeatsTheCommit(): boolean {
    const stopped = this.baseOfTheStoppedRun();
    return stopped !== null && this.startsFrom === stopped;
  }

  /**
   * The commit a correction may not start from: the stopped run's own, unless the person chose to
   * repeat it or brings what no commit has.
   */
  private stoppedCommit(): string | null {
    return this.repeatsTheCommit() || this.uncommitted ? null : this.baseOfTheStoppedRun();
  }

  private startsFromTheStoppedCommit(): boolean {
    const answer = this.lastAnswer();
    const stopped = this.stoppedCommit();
    return (
      answer !== null &&
      stopped !== null &&
      (answer.run.base ?? null) === this.startsFrom &&
      answer.report.base_sha === stopped
    );
  }

  /**
   * Whether a correction has no commit to compare with the stopped run's: its branch is gone. The
   * branch can come back at that very commit, so the start does not leave it to the daemon.
   */
  private startsFromNoCommit(): boolean {
    const answer = this.lastAnswer();
    return this.stoppedCommit() !== null && answer !== null && answer.report.base_sha == null;
  }

  /**
   * Whether the project holds another repository than the one the earlier run worked in: its name
   * can be registered for a different one meanwhile. The daemon refuses that start.
   */
  private followsElsewhere(): boolean {
    const earlier = this.followed()?.repository ?? null;
    const target = this.report()?.target;
    return earlier !== null && target != null && target.repository_id !== earlier;
  }

  // The steps and their models.

  private plan(): ExecutionPlan | null {
    const report = this.report();
    return report && (report.execution ?? NO_STEPS);
  }

  private steps(): ReadonlyArray<ExecutionStep> {
    return this.plan()?.steps ?? [];
  }

  private pickedRunner(step: ExecutionStep): string | null {
    return step.locked == null ? (this.setup()?.runners.get(step.path) ?? null) : null;
  }

  /** The runners `step` starts on with what is picked. */
  private runnersOf(step: ExecutionStep): ReadonlyArray<string> {
    const picked = this.pickedRunner(step);
    return picked === null ? ownRunners(step) : [picked];
  }

  /** The steps whose runner a request may pick. */
  private openSteps(): ReadonlyArray<ExecutionStep> {
    return this.steps().filter((step) => step.locked == null);
  }

  private choice(runner: string): ExecutionRunner | null {
    return this.plan()?.choices.find((choice) => choice.name === runner) ?? null;
  }

  private modelCalled(runner: string): string {
    const choice = this.choice(runner);
    return choice ? modelLabel(choice) : runner;
  }

  /** The models `step` starts on with what is picked. */
  private choicesOf(step: ExecutionStep): ReadonlyArray<ExecutionRunner> {
    return this.runnersOf(step)
      .map((runner) => this.choice(runner))
      .filter((choice) => choice !== null);
  }

  /**
   * The steps that start on a model that cannot launch in them, or on a runner the configuration
   * does not declare.
   */
  private blockedSteps(): ReadonlyArray<ExecutionStep> {
    const launches = (step: ExecutionStep, runner: string) => {
      const model = this.choice(runner);
      return model !== null && cannotLaunchIn(model, step) === null;
    };
    return this.steps().filter(
      (step) => !this.runnersOf(step).every((runner) => launches(step, runner)),
    );
  }

  /**
   * A model that can take the place of the ones that cannot launch in every step they stop: one
   * another step of the run uses, else the first. `null` when no pick is sure to start the run: a
   * step that keeps its own reviewers is stopped too, or the report leaves out steps that may be.
   */
  private wayAround(): Remedy | null {
    const plan = this.plan();
    const blocked = this.blockedSteps();
    if (!plan || plan.truncated || !blocked.length || blocked.some((step) => step.locked != null)) {
      return null;
    }
    const launch = plan.choices.filter(
      (choice) => !blocked.some((step) => cannotLaunchIn(choice, step)),
    );
    const used = (choice: ExecutionRunner) =>
      this.steps().some((step) => this.runnersOf(step).includes(choice.name));
    const choice = launch.find(used) ?? launch[0];
    return choice ? { kind: "use_model", runner: choice.name, model: modelLabel(choice) } : null;
  }

  private decisions(): ReadonlyArray<EarlyDecision> {
    return this.outline()?.decisions ?? [];
  }

  /**
   * Whether the run calls a workflow with agents, or may: a plan too long to list leaves out steps
   * that could. No report lists the gates of that one, and an agent of its own may settle them
   * unless the run asks at every gate. The stops of the route do not say it: they fold a call with
   * the other steps that wait on the same one.
   */
  private callsAgents(): boolean {
    const plan = this.plan();
    return plan !== null && (plan.truncated || plan.steps.some(({ path }) => path.includes("/")));
  }

  // What it says.

  title(): Title {
    const picked = this.repeatsTheCommit() ? "the same commit" : this.startsFrom;
    const from = this.project && (picked ?? this.startsUnaskedFrom());
    return {
      ...this.leadAndNote(),
      project: this.project
        ? projectLabel(this.project.name, this.project.path)
        : this.target.project,
      from: from && `${from}${this.uncommitted ? " + uncommitted" : ""}`,
      fromChanged: this.startsFrom !== null || this.uncommitted,
    };
  }

  private leadAndNote(): Pick<Title, "lead" | "note"> {
    const earlier = this.followed();
    if (earlier === null) {
      return { lead: "New run", note: null };
    }
    const lead = earlier.stoppedAt === null ? "Follow-up run" : "Run a correction";
    return { lead, note: this.noteAfter(earlier) };
  }

  /**
   * The line under the title of a run that follows `earlier`: whose change it takes in, when the
   * person left that to the daemon, and else what happens to the earlier run.
   */
  private noteAfter({ run, stoppedAt, includes, told }: Followed): string {
    const said = told && this.startsFrom === null;
    if (stoppedAt !== null) {
      return said && includes !== null
        ? "Starts from the change of that run, like the stopped one, and delivers it as well."
        : "Commit the correction before starting. The stopped run stays as it is.";
    }
    if (!said) {
      return "The finished run stays as it is.";
    }
    if (includes === null) {
      return "Your project's branch has everything the finished run delivered.";
    }
    return `Starts from the change of ${includes === run ? "the finished run" : "that run"} and delivers it as well.`;
  }

  /** The text, in the role the workflow gives it. */
  textBox(): BoxText {
    const typed = this.typed(TEXT);
    const written = this.textOpen || typed !== null || this.text !== "";
    const { label, placeholder, offer } = this.textRole();
    if (offer !== null && !written) {
      return { kind: "offered", words: offer };
    }
    const text = typed ?? this.text;
    return { kind: "shown", label, placeholder, text, words: this.wordsAt(TEXT) };
  }

  private textRole(): { label: string; placeholder: string; offer: string | null } {
    if (this.takesRequest()) {
      const described = (this.inputs() ?? [])
        .filter((input) => input.is_request)
        .map((input) => input.description?.trim())
        .find((description) => description);
      return {
        label: "Request",
        placeholder: described ?? "Describe the change or issue for this run…",
        offer: null,
      };
    }
    const plan = this.plan();
    const listed = this.listed();
    // Most workflows have agents, so one nothing speaks of yet reads as one of those.
    const hasAgents = plan ? plan.steps.length > 0 : !listed || listed.has_agents === true;
    return hasAgents
      ? {
          label: "Note for the agents",
          placeholder: "Anything they should know",
          offer: "Add a note for the agents",
        }
      : {
          label: "Run name",
          placeholder: "How it appears in your runs",
          offer: "Name this run",
        };
  }

  /** The fields of the box, in declaration order: every input a person must give. */
  fields(): ReadonlyArray<FieldView> {
    return this.ownInputs(true).map((input) =>
      this.fieldView(
        input,
        input.kind.type === "bool" ? choiceOf(input, YES_OR_NO) : controlOf(input),
      ),
    );
  }

  /** Every input the workflow can do without, in declaration order. */
  options(): ReadonlyArray<FieldView> {
    return this.ownInputs(false).map((input) => {
      const field = this.fieldView(input, controlOf(input));
      return field.control.kind === "checkbox"
        ? { ...field, label: field.description ?? field.label, description: null }
        : field;
    });
  }

  private fieldView(input: WorkflowInputView, control: Control): FieldView {
    const field = fieldOf(input);
    return {
      input: input.name,
      label: input.name,
      description: input.description ?? null,
      control,
      text: this.typed(field) ?? this.held(field) ?? input.default ?? "",
      words: this.wordsAt(field),
    };
  }

  /**
   * The words at a field: what it needs, once a start missed it, else what the engine says of the
   * value it holds.
   */
  private wordsAt(field: Field): string | null {
    const missed = this.start.kind === "unfilled" && sameField(this.start.field, field);
    if (missed && this.held(field) === null) {
      return this.wordsForMissing(field);
    }
    const issue = this.issues().find((candidate) => {
      const named = this.fieldNamed(candidate);
      return named !== null && sameField(named, field);
    });
    if (!issue) {
      return null;
    }
    return issue.kind.code === "input_missing" ? this.wordsForMissing(field) : issue.message;
  }

  private wordsForMissing(field: Field): string {
    if (field.kind === "text") {
      return "Write a request to start.";
    }
    const kind = this.input(field.name)?.kind.type;
    const verb = kind === "bool" || kind === "enum" ? "Choose" : "Fill in";
    return `${verb} ${field.name} to start.`;
  }

  /** What the box says of a workflow that asks for nothing. */
  needsNothing(): string | null {
    const workflow = this.workflow();
    const inputs = this.inputs();
    if (workflow === null || !inputs || inputs.some((it) => it.is_request || needsValue(it))) {
      return null;
    }
    return `${workflow} needs nothing from you.`;
  }

  /** The pills under the box, only the ones the workflow has a use for. */
  pills(): ReadonlyArray<Pill> {
    const workflow = this.workflow();
    const first: Pill | null =
      workflow === null
        ? null
        : {
            kind: "workflow",
            label: workflow,
            state: "default",
            opens: this.subject.kind === "draft",
          };
    return [first, this.modelPill(), this.decisionsPill(), this.optionsPill()].filter(
      (pill) => pill !== null,
    );
  }

  private modelPill(): Pill | null {
    const steps = this.openSteps();
    if (steps.length === 0) {
      return null;
    }
    const models = new Set(
      steps.flatMap((step) => this.runnersOf(step)).map((runner) => this.modelCalled(runner)),
    );
    const [one] = models;
    const changed = steps.filter((step) => this.pickedRunner(step) !== null).length;
    let label = counted(changed, "model changed", "models changed");
    if (models.size === 1 && one !== undefined) {
      label = one;
    } else if (changed === 0) {
      label = "Default models";
    }
    return pillOf("model", label, changed > 0, this.blockedSteps().length > 0);
  }

  private decisionsPill(): Pill | null {
    const everyGate = this.setup()?.asksAtEveryGate ?? false;
    const decisions = this.decisions();
    if (decisions.length === 0 && !everyGate && !this.callsAgents()) {
      return null;
    }
    const answers = this.setup()?.answers ?? new Map<string, string>();
    const given = decisions.filter((decision) => answers.has(decision.gate));
    const [only] = given;
    let label = `${given.length} decided`;
    if (everyGate) {
      label = "Asks at every gate";
    } else if (!only) {
      label = "Asks when needed";
    } else if (given.length === 1) {
      const answer = only.answers.find((offered) => offered.id === answers.get(only.gate));
      const named = answer && `${capital(only.gate)}: ${answer.label}`;
      if (named && [...named].length < NAMED_ANSWER_CHARS) {
        label = named;
      }
    }
    return pillOf("decisions", label, everyGate || given.length > 0, false);
  }

  private optionsPill(): Pill | null {
    const options = this.ownInputs(false);
    if (options.length === 0) {
      return null;
    }
    const held = this.setup()?.inputs ?? new Map<string, string>();
    const set = options.filter((input) => held.has(input.name));
    const allOff = set.every(
      (input) => input.kind.type === "bool" && held.get(input.name) === "false",
    );
    let label = counted(set.length, "option changed", "options changed");
    if (set.length === 0) {
      label = "Options";
    } else if (allOff) {
      label = counted(set.length, "option off", "options off");
    }
    const wrong = this.issues().some((issue) => {
      const field = this.fieldNamed(issue);
      return field !== null && options.some((input) => sameField(fieldOf(input), field));
    });
    return pillOf("options", label, set.length > 0, wrong);
  }

  /**
   * What stops the start, for the box to paint: every issue no field paints, and a correction that
   * starts from the commit the stopped run started from.
   */
  notice(): Notice | null {
    const says: Said[] = [];
    const waysOut: WayOut[] = [];
    const say = (lead: string, text = "") => says.push({ lead, text });
    const offer = (wayOut: WayOut) => {
      if (!waysOut.some((other) => same(other, wayOut))) {
        waysOut.push(wayOut);
      }
    };
    const offerHere = (remedy: Remedy) => offer({ at: "here", remedy });
    if (this.workflows?.length === 0 && this.workflow() === null) {
      // A check names a workflow, so here only the project can say nobody set it up.
      if (this.project?.has_config === false) {
        say(
          "Repository is not initialized",
          "(missing `.yunta/config.yaml` and no starter workflows installed).",
        );
        offer({ at: "elsewhere", action: { kind: "init_project" } });
      } else {
        say("No workflows are available in this repository yet.");
        offer({ at: "elsewhere", action: { kind: "inspect_workflow", workflow: "" } });
      }
    }
    if (this.start.kind === "failed" && same(this.request(), this.start.run)) {
      say(sentence(this.start.error.fix));
      offerHere({ kind: "try_again" });
    }
    const issues = this.issues().filter((issue) => this.fieldNamed(issue) === null);
    const has = (code: PreflightIssueKind["code"]) =>
      issues.some((issue) => issue.kind.code === code);
    const stoppedProvider = has("provider") || has("gateway_unavailable");
    const wayAround = this.wayAround();
    for (const issue of issues) {
      const { kind } = issue;
      if (kind.code === "provider") {
        say(
          `${this.providerCalled(kind.provider)} is not available here.`,
          kind.binary == null
            ? `${sentence(issue.message)} ${sentence(issue.fix)}`.trimEnd()
            : this.wordsForBinary(issue, kind.binary, wayAround !== null),
        );
      } else {
        say(sentence(issue.message), sentence(issue.fix));
      }
    }
    if (wayAround) {
      offerHere(wayAround);
    }
    if (stoppedProvider) {
      offerHere({ kind: "check_again" });
    }
    if (this.followsElsewhere()) {
      const ended = this.baseOfTheStoppedRun() === null ? "finished" : "stopped";
      say(
        `This project is not the repository of the ${ended} run.`,
        "Register that repository again, then check again.",
      );
      offerHere({ kind: "check_again" });
    } else if (this.startsFromTheStoppedCommit()) {
      say("The commit has not changed.", "Commit your fix first or explicitly repeat this commit.");
      offerHere({ kind: "repeat_commit" });
      offerHere({ kind: "check_again" });
    }
    for (const issue of issues) {
      const action = elsewhere(issue);
      if (action) {
        offer({ at: "elsewhere", action });
      }
    }
    if (has("override_invalid")) {
      offerHere({ kind: "clear_models_and_decisions" });
    }
    return says.length > 0 ? { says, waysOut } : null;
  }

  /** The name people know `provider` by, when a runner of it is on offer. */
  private providerCalled(provider: string): string {
    const choice = this.plan()?.choices.find((candidate) => candidate.provider === provider);
    return choice?.provider_name ?? provider;
  }

  private wordsForBinary(issue: PreflightIssue, binary: string, another: boolean): string {
    const confirmed = this.lastAnswer()?.confirmed.some((other) => same(other, issue));
    const again = confirmed ? ", checked just now" : "";
    const other = another ? " or use another model" : "";
    return `\`${binary}\` is not on PATH${again}. Install it${other}.`;
  }

  /** What the run does, under the box: its sentence and the stops of its route. */
  outline(): RunOutline | null {
    return this.report()?.outline ?? null;
  }

  /**
   * What a person should know before the start and does not stop it, under what the run does: that
   * the provider of a model in use ran out of quota lately, that no pick reaches some of the
   * steps, and what the report warns of.
   */
  warnings(): ReadonlyArray<string> {
    const ranOut = this.steps().flatMap((step) =>
      this.choicesOf(step)
        .filter((model) => !cannotLaunchIn(model, step))
        .flatMap((model) => model.warning ?? []),
    );
    const leftOut = this.plan()?.truncated ? [STEPS_LEFT_OUT] : [];
    return [...new Set([...ranOut, ...leftOut, ...(this.report()?.warnings ?? [])])];
  }

  /** The runs to start again from, newest first, while the person has written nothing. */
  recentRuns(): ReadonlyArray<RecentRun> {
    const written = [TEXT, ...this.ownInputs(true).map(fieldOf)];
    if (
      this.followed() !== null ||
      this.isStarting() ||
      written.some((field) => this.held(field) !== null)
    ) {
      return [];
    }
    return this.recent.filter((run) => this.offers(run.workflow)).slice(0, RECENT_RUNS_SHOWN);
  }

  /** What the start control reads. */
  startLabel(): string {
    return this.isStarting() ? "Starting…" : "Start run";
  }

  // The pickers.

  /**
   * The workflows whose name or description holds `search`, whatever its case, by where they come
   * from. The closest is the first row, the one Enter takes, and a group with no match is left
   * out.
   */
  workflowPicker(search: string): ReadonlyArray<WorkflowGroup> {
    const wanted = search.trim().toLowerCase();
    const onScreen = this.workflow();
    const found = (this.workflows ?? [])
      .map((workflow) => ({
        workflow,
        distance: distanceTo(workflow, wanted),
        heading: comesFrom(workflow),
      }))
      .filter(({ distance }) => distance >= 0)
      .toSorted(
        (one, other) =>
          one.distance - other.distance ||
          WORKFLOW_HEADINGS.indexOf(one.heading) - WORKFLOW_HEADINGS.indexOf(other.heading),
      );
    return [...new Set(found.map(({ heading }) => heading))].map((heading) => ({
      heading,
      rows: found
        .filter((each) => each.heading === heading)
        .map(({ workflow }) => ({
          name: workflow.name,
          shape: workflowShape(workflow),
          description: workflow.description,
          picked: workflow.name === onScreen,
        })),
    }));
  }

  /** The models to pick from, or `null` when there is no model pill to open it from. */
  modelPicker(): ModelPicker | null {
    const plan = this.plan();
    const open = this.openSteps();
    if (!plan || open.length === 0) {
      return null;
    }
    const [only] = plan.steps;
    if (only && plan.steps.length === 1) {
      return { kind: "step", step: only.path, rows: this.modelRows(plan, only) };
    }
    const changed = open.some((step) => this.pickedRunner(step) !== null);
    const used = new Set(open.flatMap((step) => this.runnersOf(step)));
    const [one] = used;
    const everyStepRuns = changed && used.size === 1 ? one : undefined;
    return {
      kind: "steps",
      all: [
        {
          runner: null,
          label: "Workflow default",
          detail: "",
          note: null,
          picked: !changed,
        },
        ...plan.choices.map((choice) => {
          const row = this.modelRow(choice, cannotLaunchInAny(choice, open));
          const note = leavesSome(choice, open) ?? row.note;
          return { ...row, note, picked: choice.name === everyStepRuns };
        }),
      ],
      byStep: changed && everyStepRuns === undefined,
      steps: plan.steps.map((step) => ({ step: step.path, models: this.stepModels(plan, step) })),
    };
  }

  private stepModels(plan: ExecutionPlan, step: ExecutionStep): Models {
    const inForce = this.runnersOf(step);
    if (step.locked == null) {
      const [runner] = inForce;
      const model = runner === undefined ? null : this.choice(runner);
      const reads = plan.choices.filter((each) => model && modelLabel(each) === modelLabel(model));
      const own = model && reads.length > 1 ? runnerLabel(model) : "";
      return {
        kind: "open",
        rows: this.modelRows(plan, step),
        changed: this.pickedRunner(step) !== null,
        words: [own, runner && this.wordsUnder(runner, step)].filter(Boolean).join(". "),
      };
    }
    const called = inForce.map((runner) => this.modelCalled(runner));
    const models = called.map((model, at) =>
      called.filter((each) => each === model).length > 1 ? `${model} · ${inForce[at]}` : model,
    );
    const several = models.length > 1;
    const why = several
      ? `${models.slice(0, -1).join(", ")} and ${models.at(-1)}, by design of this step.`
      : step.locked;
    const said = inForce.flatMap((runner, at) => {
      const words = this.wordsUnder(runner, step);
      return words ? [several ? `${models[at]}: ${words}` : words] : [];
    });
    return {
      kind: "locked",
      label: several ? `${models.length} reviewers` : models.join(""),
      words: [why, said.join(". ")].filter(Boolean).join(" "),
    };
  }

  /**
   * What a person should know of the model of `runner` in `step`: its mark, and what takes over from
   * it.
   */
  private wordsUnder(runner: string, step: ExecutionStep): string {
    const model = this.choice(runner);
    const { note, after } = model
      ? this.saidOf(model, cannotLaunchIn(model, step))
      : { note: notDeclared(runner), after: "" };
    return [note?.words, after].filter(Boolean).join(". ");
  }

  /**
   * The choices of `step`, after the runner it starts on when the configuration does not declare
   * it: a list with no row in force would read as if another were.
   */
  private modelRows(plan: ExecutionPlan, step: ExecutionStep): ReadonlyArray<ModelRow> {
    const own = ownRunners(step);
    const inForce = this.runnersOf(step);
    const undeclared = inForce.filter((runner) => this.choice(runner) === null);
    return [
      ...undeclared.map((runner) => ({
        runner,
        label: runner,
        detail: "",
        note: notDeclared(runner),
        picked: true,
      })),
      ...plan.choices.map((choice) => {
        const row = this.modelRow(choice, cannotLaunchIn(choice, step));
        return {
          ...row,
          note: row.note ?? (own.includes(choice.name) ? DEFAULT : null),
          picked: inForce.includes(choice.name),
        };
      }),
    ];
  }

  /**
   * What is wrong with `choice`, which `stop` keeps from launching, and what takes over from it,
   * in order, when its provider refuses the account. Nothing does from one that cannot launch.
   */
  private saidOf(
    choice: ExecutionRunner,
    stop: LaunchIssueView | null,
  ): { note: ModelNote | null; after: string } {
    if (stop) {
      const words = CANNOT_LAUNCH[stop.code] ?? "Not available";
      return { note: { kind: "cannot_launch", words, why: sentence(stop.message) }, after: "" };
    }
    const after = choice.fallback.map((runner) => this.modelCalled(runner));
    return {
      note:
        choice.warning == null
          ? null
          : { kind: "ran_out", words: "Quota warning", why: choice.warning },
      after: after.length > 0 ? `Falls back to ${after.join(", then ")}` : "",
    };
  }

  /** The row of `choice`, which `stop` keeps from launching. */
  private modelRow(choice: ExecutionRunner, stop: LaunchIssueView | null): ModelRow {
    const { note, after } = this.saidOf(choice, stop);
    return {
      runner: choice.name,
      label: modelLabel(choice),
      detail: [runnerLabel(choice), after].filter(Boolean).join(". "),
      note,
      picked: false,
    };
  }

  decisionPicker(): DecisionPicker {
    const everyGate = this.setup()?.asksAtEveryGate ?? false;
    const answers = this.setup()?.answers;
    const decisions = this.decisions();
    return {
      whenToAsk: [
        {
          atEveryGate: false,
          label: "Ask when needed",
          detail:
            decisions.length === 0 || decisions.some((decision) => decision.recommended)
              ? "The agent settles what it can. You decide the rest."
              : "Asks what you have not decided below.",
          picked: !everyGate,
        },
        {
          atEveryGate: true,
          label: "Ask at every gate",
          detail: "Nothing gets past a gate without you.",
          picked: everyGate,
        },
      ],
      early: decisions.map((decision) => ({
        gate: decision.gate,
        question: decision.question,
        unanswered: decision.recommended && !everyGate ? "Agent decides" : ASK_ME,
        answers: decision.answers,
        answer: everyGate ? null : (answers?.get(decision.gate) ?? null),
        off: everyGate,
      })),
    };
  }

  /** The branches a run can start from, or `null` until the project is read. */
  startFromPicker(): StartFromPicker | null {
    const { project } = this;
    if (!project) {
      return null;
    }
    // The first note of a branch is the one it is listed with.
    const notes = new Map<string, BranchRow["note"]>();
    const list = (branch: string | null | undefined, note: BranchRow["note"]) => {
      if (branch != null && !notes.has(branch)) notes.set(branch, note);
    };
    list(this.changeToStartFrom(), "Finished run");
    list(project.base, "Project default");
    list(project.checked_out, "Checked out");
    for (const branch of project.branches) list(branch, null);
    const from = this.startsFrom ?? this.startsUnaskedFrom();
    const files = counted(project.uncommitted_files, "file", "files");
    return {
      branches: [...notes].map(([branch, note]) => ({ branch, note, picked: branch === from })),
      uncommitted:
        project.uncommitted_files > 0 || this.uncommitted
          ? {
              included: this.uncommitted,
              detail: `${files} in your checkout. Left out unless you say so.`,
            }
          : null,
    };
  }
}

/** The screen's title: `New run in payments-api from main`. A part nothing says yet is `null`. */
export interface Title {
  readonly lead: string;
  readonly project: string | null;
  /**
   * The branch or the commit the run starts from, and the uncommitted changes when they are
   * included.
   */
  readonly from: string | null;
  /** Whether `from` differs from what the project starts from. */
  readonly fromChanged: boolean;
  /** The line under the title. */
  readonly note: string | null;
}

export function titleText({ lead, project, from }: Title): string {
  return `${lead}${project ? ` in ${project}` : ""}${from ? ` from ${from}` : ""}`;
}

/** The text of the box. */
export type BoxText =
  | ({ readonly kind: "shown" } & TextBox)
  /**
   * The workflow asks for no text and the person wrote none: the words that offer it, taken with
   * an `open_text`.
   */
  | { readonly kind: "offered"; readonly words: string };

export interface TextBox {
  readonly label: string;
  readonly placeholder: string;
  readonly text: string;
  /** What is wrong with it. */
  readonly words: string | null;
}

/** One declared input as a screen paints it. */
export interface FieldView {
  /** The input's name, as a `Field` and a `choose` take it. */
  readonly input: string;
  readonly label: string;
  /** The placeholder of a field of the box, the line beside an option. */
  readonly description: string | null;
  readonly control: Control;
  /** The person's text or value, else the default, else nothing. */
  readonly text: string;
  /** What is wrong with it. */
  readonly words: string | null;
}

export type Control =
  /** Text of one line. */
  | { readonly kind: "short_text" }
  /** Text of many lines, for a document. */
  | { readonly kind: "long_text" }
  | { readonly kind: "choice"; readonly choices: ReadonlyArray<Choice> }
  /** `true` when it is on, `false` when it is off. */
  | { readonly kind: "checkbox" };

/** One value of a `choice` control. */
export interface Choice {
  readonly value: string;
  readonly label: string;
}

export interface Pill {
  readonly kind: PillKind;
  readonly label: string;
  readonly state: PillState;
  /** Whether it opens a picker. The workflow of a correction does not change. */
  readonly opens: boolean;
}

export type PillKind = "workflow" | "model" | "decisions" | "options";

/** What a reader who does not see the pill's icon is told it is. */
export const PILL_NAMES: Readonly<Record<PillKind, string>> = {
  workflow: "Workflow",
  model: "Model",
  decisions: "Decisions",
  options: "Options",
};

/** `changed` when the person picked something else, `problem` when what stops the start is there. */
export type PillState = "default" | "changed" | "problem";

/** What stops the start and what a person can do about it. */
export interface Notice {
  readonly says: ReadonlyArray<Said>;
  /** Each once, the first the one to try first. */
  readonly waysOut: ReadonlyArray<WayOut>;
}

/** One thing a `Notice` says. Backticks mark code. */
export interface Said {
  /** The sentence to read first. */
  readonly lead: string;
  /** The rest, empty when the lead says it all. */
  readonly text: string;
}

export interface WorkflowGroup {
  readonly heading: string;
  readonly rows: ReadonlyArray<WorkflowRow>;
}

export interface WorkflowRow {
  readonly name: string;
  /** How long it is and what it asks for: `4 steps · 2 fields`. */
  readonly shape: string;
  readonly description: string;
  readonly picked: boolean;
}

export type ModelPicker =
  /** The workflow has one step, whose models are the whole picker. */
  | { readonly kind: "step"; readonly step: string; readonly rows: ReadonlyArray<ModelRow> }
  | {
      readonly kind: "steps";
      /** Picks for every step a request may pick for. */
      readonly all: ReadonlyArray<ModelRow>;
      /** The steps differ, so no row of `all` is picked and it reads `CHOSEN_BY_STEP`. */
      readonly byStep: boolean;
      readonly steps: ReadonlyArray<StepModels>;
    };

export function modelPickerHeading(picker: ModelPicker): string {
  return picker.kind === "step" ? "Model" : "Models";
}

export interface StepModels {
  readonly step: string;
  readonly models: Models;
}

/** The models of a step, with the `words` that stand under them. */
export type Models =
  | {
      readonly kind: "open";
      readonly rows: ReadonlyArray<ModelRow>;
      readonly changed: boolean;
      /** The mark of the one in force, and what takes over from it. */
      readonly words: string;
    }
  /** The step keeps its own. */
  | { readonly kind: "locked"; readonly label: string; readonly words: string };

export interface ModelRow {
  /** What a `pick_model` takes: `null` gives each step its own back. */
  readonly runner: string | null;
  readonly label: string;
  /** The runner, what people call its provider, and the models that take over from it. */
  readonly detail: string;
  readonly note: ModelNote | null;
  readonly picked: boolean;
}

/** `words` stand at the end of the row, and `why` says the same in full under it. */
export type ModelNote =
  /** The step's own. */
  | { readonly kind: "default"; readonly words: string; readonly why: null }
  /** It cannot be picked. */
  | { readonly kind: "cannot_launch"; readonly words: string; readonly why: string }
  /** Some of the steps cannot have it. A pick for all of them leaves those as they are. */
  | { readonly kind: "some_steps"; readonly words: string; readonly why: string }
  /** Its provider ran out of quota lately. It can be picked all the same. */
  | { readonly kind: "ran_out"; readonly words: string; readonly why: string };

export interface DecisionPicker {
  readonly whenToAsk: readonly [WhenToAsk, WhenToAsk];
  /** Under `DECIDE_EARLY`. */
  readonly early: ReadonlyArray<EarlyRow>;
}

export interface WhenToAsk {
  /** What an `ask_at_every_gate` takes. */
  readonly atEveryGate: boolean;
  readonly label: string;
  readonly detail: string;
  readonly picked: boolean;
}

/** A gate a person can answer before the start. */
export interface EarlyRow {
  readonly gate: string;
  readonly question: string;
  /** What the row reads, and offers first, while the person has not answered. */
  readonly unanswered: string;
  readonly answers: ReadonlyArray<EarlyAnswer>;
  /** The id of the answer given. */
  readonly answer: string | null;
  /** Every gate asks, so no answer is taken. */
  readonly off: boolean;
}

export interface StartFromPicker {
  readonly branches: ReadonlyArray<BranchRow>;
  /** `INCLUDE_UNCOMMITTED`, while there is something to include. */
  readonly uncommitted: { readonly included: boolean; readonly detail: string } | null;
}

export interface BranchRow {
  readonly branch: string;
  readonly note: "Finished run" | "Project default" | "Checked out" | null;
  readonly picked: boolean;
}

const NO_STEPS: ExecutionPlan = { steps: [], choices: [], truncated: false };

/** What the screen says of a run with more steps than a report lists. */
const STEPS_LEFT_OUT =
  "This run has more steps than the model picker lists. The rest keep their own models.";

const DEFAULT: ModelNote = { kind: "default", words: "Default", why: null };

/** What the row of a model says of what stops it, where "Not available" says too little. */
const CANNOT_LAUNCH: Readonly<Record<string, string>> = {
  provider_binary_not_found: "Not installed",
  fallback_cannot_launch: "Fallback not available",
};

const YES_OR_NO: ReadonlyArray<Choice> = [
  { value: "true", label: "Yes" },
  { value: "false", label: "No" },
];

function emptySetup(): Setup {
  return { inputs: new Map(), runners: new Map(), answers: new Map(), asksAtEveryGate: false };
}

/** `held` in the order of its names, so two requests that hold the same read the same. */
function byName(held: ReadonlyMap<string, string>): Record<string, string> {
  return Object.fromEntries([...held].toSorted(([a], [b]) => (a < b ? -1 : 1)));
}

/** Whether `a` and `b`, each built here or read from one kind of answer, hold the same. */
function same(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

export function sameField(a: Field, b: Field): boolean {
  return same(a, b);
}

/** Whether a person must give `input` a value: required, and the workflow gives no default. */
function needsValue(input: WorkflowInputView): boolean {
  return input.required && input.default == null;
}

/**
 * The text held for `input` once a person leaves it as `text`: the trimmed text, or `null` when
 * that is empty or the declared default, which the engine applies itself.
 */
function heldText(input: WorkflowInputView, text: string): string | null {
  const trimmed = text.trim();
  return trimmed === "" || trimmed === input.default ? null : trimmed;
}

/** The report a start was refused with, when `error` is that refusal. */
function refusedReport(error: DaemonError): PreflightReport | null {
  if (error.rule !== PREFLIGHT_REFUSAL_RULE || typeof error.data !== "object") {
    return null;
  }
  const report = error.data as Partial<PreflightReport> | null;
  return Array.isArray(report?.issues) ? (report as PreflightReport) : null;
}

/**
 * What a person calls the project `name`, which lives at `path`; `null` is the daemon's own. The
 * daemon's name for the directory it was started in says nothing, so that one goes by its
 * directory.
 */
export function projectLabel(name: string | null, path: string | null | undefined): string {
  if (name !== null && name !== DAEMON_PROJECT) {
    return name;
  }
  return path?.split("/").findLast((part) => part !== "") ?? "default project";
}

/**
 * The projects to pick from, each directory once. The daemon lists the one it was started in as
 * its own, and again by name once somebody registers it: the one `inUse` stays, else the one with
 * a name.
 */
export function projectsToPick(
  listed: ReadonlyArray<ProjectChoice>,
  inUse: string | null,
): ReadonlyArray<ProjectChoice> {
  const own = listed.find((project) => project.name === null);
  const named = listed.filter((project) => project !== own && project.path === own?.path);
  if (!own?.path || named.length === 0) {
    return listed;
  }
  const dropped = inUse === null ? named : [own];
  return listed.filter((project) => !dropped.includes(project));
}

/** The runners the workflow gives `step`, whatever the request the report answers picked. */
function ownRunners(step: ExecutionStep): ReadonlyArray<string> {
  return step.replaces?.length ? step.replaces : step.runners;
}

function fieldOf(input: WorkflowInputView): Field {
  return input.is_request ? TEXT : { kind: "input", name: input.name };
}

function controlOf(input: WorkflowInputView): Control {
  switch (input.kind.type) {
    case "text":
    case "int":
      return { kind: "short_text" };
    case "document":
      return { kind: "long_text" };
    case "bool":
      return { kind: "checkbox" };
    case "enum":
      return choiceOf(
        input,
        (input.values ?? []).map((value) => ({ value, label: value })),
      );
  }
}

/** A choice among `values`, the first to choose none where the workflow gives no default. */
function choiceOf(input: WorkflowInputView, values: ReadonlyArray<Choice>): Control {
  const none = input.default == null ? [{ value: "", label: "Select…" }] : [];
  return { kind: "choice", choices: [...none, ...values] };
}

function pillOf(kind: PillKind, label: string, changed: boolean, problem: boolean): Pill {
  const state = problem ? "problem" : changed ? "changed" : "default";
  return { kind, label, state, opens: true };
}

/** What people call the model a runner starts. */
function modelLabel(runner: ExecutionRunner): string {
  const model = runner.model ?? `${runner.provider_name} default`;
  return runner.effort == null ? model : `${model} · ${runner.effort}`;
}

/** The mark of a `runner` the configuration does not declare. */
function notDeclared(runner: string): ModelNote {
  return {
    kind: "cannot_launch",
    words: "Not declared",
    why: `The configuration declares no runner \`${runner}\`.`,
  };
}

/** What tells a runner from another with the same model. */
function runnerLabel(runner: ExecutionRunner): string {
  return `${runner.name} · ${runner.provider_name}`;
}

/**
 * What `row` reads in a list of `rows` that has no room for details: its model, its runner while
 * another row has the same model, and its mark. The one in force reads its model alone, because
 * the closed list shows it and its mark stands under the step.
 */
export function nameAmong(row: ModelRow, rows: ReadonlyArray<ModelRow>): string {
  if (row.picked) {
    return row.label;
  }
  const same = rows.filter(({ label }) => label === row.label).length > 1;
  const mark = row.note?.why == null ? null : row.note.words;
  return [row.label, same ? row.runner : null, mark].filter(Boolean).join(" · ");
}

/** Why no session of `step` starts on `model`, or `null` when one can. */
function cannotLaunchIn(model: ExecutionRunner, step: ExecutionStep): LaunchIssueView | null {
  return model.blocked?.[step.loads] ?? null;
}

/** Why none of `steps` can start on `model`, or `null` when one can. */
function cannotLaunchInAny(
  model: ExecutionRunner,
  steps: ReadonlyArray<ExecutionStep>,
): LaunchIssueView | null {
  const stops = steps.map((step) => cannotLaunchIn(model, step));
  return stops.every((stop) => stop !== null) ? (stops[0] ?? null) : null;
}

/** Which of `steps` a pick of `model` for all of them leaves as they are, when it is not all. */
function leavesSome(model: ExecutionRunner, steps: ReadonlyArray<ExecutionStep>): ModelNote | null {
  const left = steps.filter((step) => cannotLaunchIn(model, step) !== null);
  const [first] = left;
  const stop = first && cannotLaunchIn(model, first);
  if (!stop || left.length === steps.length) {
    return null;
  }
  const keep =
    left.length === 1
      ? `\`${first.path}\` keeps its model.`
      : `${left.length} steps keep their models.`;
  const why = `${sentence(stop.message)} ${keep}`;
  return { kind: "some_steps", words: "Not in every step", why };
}

/** Where workflows come from, in the order they list. */
const WORKFLOW_HEADINGS = ["Installed", "This project", "Yours"] as const;

/** The heading a workflow lists under: a name with a slash is one a pack installed. */
function comesFrom(workflow: WorkflowSummaryView): (typeof WORKFLOW_HEADINGS)[number] {
  if (workflow.name.includes("/")) {
    return "Installed";
  }
  return workflow.place.kind === "person" ? "Yours" : "This project";
}

/**
 * How far a workflow is from `search`, in lower case: its name, then its name without where it
 * comes from, what opens either, what the name holds and what the description holds. -1 when
 * nothing of it does.
 */
function distanceTo({ name, description }: WorkflowSummaryView, search: string): number {
  const full = name.toLowerCase();
  const own = full.slice(full.lastIndexOf("/") + 1);
  return [
    full === search,
    own === search,
    [full, own].some((each) => each.startsWith(search)),
    full.includes(search),
    description.toLowerCase().includes(search),
  ].indexOf(true);
}

function workflowShape(workflow: WorkflowSummaryView): string {
  const steps = counted(workflow.node_count, "step", "steps");
  const inputs = workflow.inputs ?? [];
  const fields = inputs.filter((input) => !input.is_request && needsValue(input)).length;
  if (fields > 0) {
    return `${steps} · ${counted(fields, "field", "fields")}`;
  }
  return inputs.some((input) => input.is_request) ? steps : `${steps} · no request`;
}

/** The place that settles `issue`, for one this screen has no remedy of its own for. */
function elsewhere({ kind, remediation }: PreflightIssue): RemediationAction | null {
  if (!remediation || kind.code === "provider" || kind.code === "override_invalid") {
    return null;
  }
  // The other layers belong to the machine and the organization: no screen edits them.
  const edits =
    remediation.kind !== "edit_config" || ["project", "person"].includes(remediation.scope);
  return edits ? remediation : null;
}

function counted(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

/**
 * `text` with a capital first. One that opens with a name of the code keeps its case, which is
 * part of the name.
 */
function capital(text: string): string {
  const [word = ""] = text.trimStart().split(/\s/);
  if (/[_./:]/.test(word.replace(/[:.]+$/, ""))) {
    return text;
  }
  const [first = "", ...rest] = text;
  return first.toUpperCase() + rest.join("");
}

/** The engine's words as a sentence: a capital to open it and a period to close it. */
function sentence(words: string): string {
  const opened = capital(words.trim());
  return opened === "" || /[.!?]$/.test(opened) ? opened : `${opened}.`;
}
