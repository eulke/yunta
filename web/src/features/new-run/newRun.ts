// What a New run screen holds, sends and says: the state machine the web paints, with no RPC, no
// clock, no painting and no key names.
//
// `NewRun` in `crates/render/src/new_run.rs` is its twin, which the terminal and the desktop
// paint. `crates/testkit/data/new_run_script.json` is the script that proves both: a rule every
// screen shares is a case there, and a change to one twin is a change to the other.
//
// One `NewRun` is one project's screen. What a person does goes in through `act`, what the daemon
// answers through one method per answer, and a `Reaction` comes out: the calls to send and where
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
// The models of a run are picked by the name the workflow asks for, one row for all its steps, in a picker
// that lives here from its `open` to its `close` (`../models/modelPicker` has its rules). Moving in
// it changes what is held and painted at once and asks nothing: the check goes out when it closes.
// Two roles can share one configured profile and still take separate picks. Only the plan's profile
// key identifies the model, effort, icon and fallbacks.
//
// A pick is held only where it differs from what the workflow or the project says, so no request
// carries a default and applying the default stays the daemon's. What is painted is derived from
// what is held and from the last report. An issue of that report is painted while the part of the
// request it judged stands as it was, so taking a way out clears its words before the next report
// arrives.
//
// What a run may use is one more thing a person can set (`./limit`): the daemon reads the amounts
// and says which limit holds, and a plan that is nearly used is told and holds nothing back.

import type { ProjectChoice } from "../../components/projectChoices";
import { shortRunId } from "../../lib/format";
import { type PresentedError, presentError } from "../../lib/presentError";
import { counted } from "../../lib/words";
import {
  type EarlyAnswer,
  type EarlyDecision,
  type ExecutionAgentProfile,
  type ExecutionFallback,
  type ExecutionPlan,
  type ExecutionProvider,
  type ExecutionSeat,
  type ExecutionStep,
  type KnownCli,
  type LaunchIssueView,
  type Measure,
  type Model,
  type ModelPick,
  type PastRunUsage,
  PREFLIGHT_REFUSAL_RULE,
  type PreflightIssue,
  type PreflightIssueKind,
  type PreflightReport,
  type ProjectView,
  type ProtocolError,
  type ProviderModelsView,
  type Refresh,
  type RemediationAction,
  type RunOutline,
  type RunPreflightParams,
  type RunRequest,
  type RunStartParams,
  type RunView,
  type WorkflowInputView,
  type WorkflowSummaryView,
  type WorkflowUsageParams,
  type WorkflowUsageView,
} from "../../protocol/generated";
import { effortFor, modelWords, spokenModel } from "../models/model";
import {
  CHOOSE_A_MODEL,
  choiceOf as choiceOfExact,
  FALLBACK_CANNOT_LAUNCH,
  type Footer,
  type ModelChoice,
  ModelLists,
  type ModelRef,
  type ModelsView,
  NOT_ALLOWED,
  NOT_IN_EVERY_STEP,
  Offer,
  OpenPicker,
  type OtherReviewer,
  type PickerAction,
  type Provider,
  STARTS,
  type Starts,
  sameModel,
  wordsOfStop,
} from "../models/modelPicker";
import type { AgentProfileLabel } from "../models/roleBinding";
import { capital, listed, sentence, timeAgo } from "../models/words";
import {
  amountIn,
  asWritten,
  LIMIT_FOR_THIS_RUN,
  type LimitPicker,
  type LowPlans,
  limitField,
  limitLabel,
  limitSetBy,
  limitSpoken,
  limitToAsk,
  lowPlans,
  MEASURES,
  type OwnLimit,
  pastRuns,
} from "./limit";

/** The label that opens what the summary leaves out, and the one that closes it. */
export const DETAILS = "Details";
export const HIDE_DETAILS = "Hide details";
/** The heading over `recentRuns`. */
export const RECENT_RUNS = "Start from a recent run";
/** What the workflow picker says when the search leaves no row. */
export const NO_WORKFLOW_MATCHES = "No workflow matches.";
/** The last line of the model picker. */
export const MODELS_SCOPE = "Applies to this run only.";
/** The row over the others in the model picker. */
export const ALL_STEPS = "All steps";
/** What it reads while the steps differ. */
const CHOOSE_ONE_FOR_ALL = "Choose one for all";
/** The action that splits a row into its steps. */
export const CHOOSE_BY_STEP = "Choose by step";
/** The action that gives every step back the model of its profile. */
export const BACK_TO_DEFAULTS = "Back to the defaults";
/** The heading over the gates a person can answer before the start. */
export const DECIDE_EARLY = "Decide now, if you already know";
export const INCLUDE_UNCOMMITTED = "Include uncommitted changes";

const ASK_ME = "Ask me";

/** What the screen says of a run with more steps than a report lists. */
const STEPS_LEFT_OUT =
  "This run has more steps than the model picker lists. A step it leaves out runs with the model of its agent profile.";

/** The tag of the model a row has while nobody picks another. */
const WORKFLOW_DEFAULT = "Workflow default";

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
 * What a New run screen writes into: the text, one declared input, or an amount of the limit. The
 * text is the one text of the run, whatever the workflow uses it for: every input bound to the
 * request reads it. An amount is empty for no limit.
 */
export type Field =
  | { readonly kind: "text" }
  | { readonly kind: "input"; readonly name: string }
  | { readonly kind: "limit"; readonly measure: Measure };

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
  | { readonly kind: "models"; readonly action: ModelsAction }
  /** Opens `limitPicker`, which reads what the last runs of the workflow used. */
  | { readonly kind: "open_limit" }
  /** Answers `gate` before the run reaches it, or takes the answer back. */
  | { readonly kind: "decide"; readonly gate: string; readonly answer: string | null }
  | { readonly kind: "ask_at_every_gate"; readonly on: boolean }
  | { readonly kind: "start_from"; readonly branch: string }
  | { readonly kind: "include_uncommitted"; readonly on: boolean }
  | { readonly kind: "start" }
  | { readonly kind: "take"; readonly remedy: Remedy };

/**
 * What a person does in the model picker. Any other `Action` closes it, but typing in a field or
 * leaving one.
 */
export type ModelsAction =
  /** Opens it: on the rows, or on the models at once when the run has one row. */
  | { readonly kind: "open" }
  /** Goes into the models of a row. */
  | { readonly kind: "enter"; readonly sessions: Sessions }
  /** Goes back from the models to the rows. */
  | { readonly kind: "back" }
  /** Splits the row on screen into one for each of its steps, and goes back to the rows. */
  | { readonly kind: "choose_by_step" }
  /** Gives every step back the model of its profile. */
  | { readonly kind: "back_to_defaults" }
  /**
   * Something in the models of the row on screen. Enter in the search is a `take_first_match`,
   * then a `close`.
   */
  | { readonly kind: "picker"; readonly action: PickerAction }
  /** Closes it, which checks what was picked. */
  | { readonly kind: "close" };

/** Which sessions of a run a row of the model picker is for. */
export type Sessions =
  /** Those of every step, but the steps whose reviewers must differ. */
  | { readonly kind: "all" }
  /** Those the workflow gives to a role and no other row has. */
  | { readonly kind: "of_role"; readonly role: string }
  /**
   * Those of one step on a role, once the person chose by step, or when the step's reviewers must
   * differ and its role works in others too.
   */
  | { readonly kind: "of_step"; readonly step: string; readonly role: string }
  /** Another occurrence of the same workflow role in a parallel review. */
  | { readonly kind: "of_reviewer"; readonly step: string; readonly reviewRole: string };

const EVERY_STEP: Sessions = { kind: "all" };

/** What a step asks of the screen that made it: the calls to send and where the focus goes. */
export interface Reaction {
  /** In this order. */
  readonly send: ReadonlyArray<Call>;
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
  | { readonly kind: "start"; readonly params: RunStartParams }
  /**
   * `provider.models`. Its answer goes back with its `refresh` to `modelsListed`, or its error to
   * `modelsUnlisted`.
   */
  | { readonly kind: "list_models"; readonly refresh: Refresh }
  /**
   * `workflow.usage`. Its answer goes back with its workflow to `usageRead`, or its error to
   * `usageUnread`.
   */
  | { readonly kind: "read_usage"; readonly params: WorkflowUsageParams };

/**
 * Which `run.preflight` of a `NewRun` an answer is for. Not the request that call carries: a
 * person can ask the same one twice, and only the last answer counts.
 */
export type Question = number;

/** Where the focus goes. */
export type Focus =
  /** A field of the box, or one of `options` or of `limitPicker`, whose picker the screen opens. */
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
  /** Gives this model to every step whose own cannot launch. */
  | { readonly kind: "use_model"; readonly model: ModelChoice }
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
        return `Use ${wayOut.remedy.model.name}`;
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
    case "edit_execution":
      return "Open agent settings";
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

/** When both layers need an edit, the button and keyboard focus identify the same destination. */
export function noticeButtonLabel(wayOut: WayOut, notice: Notice | null): string {
  if (wayOut.at === "elsewhere" && wayOut.action.kind === "edit_execution") {
    const { scope } = wayOut.action;
    const bothLayers = notice?.waysOut.some(
      (other) =>
        other.at === "elsewhere" &&
        other.action.kind === "edit_execution" &&
        other.action.scope !== scope,
    );
    if (bothLayers)
      return scope === "person" ? "Open personal agent settings" : "Open project agent settings";
  }
  return wayOutLabel(wayOut);
}

/** What the daemon answered instead of what it was asked for. */
export type DaemonError = ProtocolError;

/** A failed start can still create a run if the reply is lost. */
export function presentStartError(error: DaemonError): PresentedError {
  const presented = presentError(error);
  if (
    (error.code === "unavailable" &&
      (error.rule === "daemon_disconnected" ||
        error.rule === "request_timeout" ||
        error.rule === "http_body")) ||
    (error.code === "internal" && error.rule === "invalid_rpc_response")
  ) {
    return {
      problem: "Yunta lost the connection before confirming whether the run started.",
      fix: "Check runs.",
      technical: presented.technical,
    };
  }
  return presented;
}

/** A run's request and workflow, to start another like it. */
export interface RecentRun {
  readonly request: string;
  readonly workflow: string;
}

/** A draft keeps only the last start until an edit or a successful reply. */
type Subject =
  | {
      readonly kind: "draft";
      picked: string | null;
      sent: { readonly request: RunRequest; readonly key: string } | null;
    }
  | Followed;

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
  /** Names the screen to the daemon, before the number of each request in `sent`. */
  readonly sendsAs: string;
  /** The requests that went to the daemon, each once. */
  readonly sent: RunRequest[];
}

/**
 * The daemon answers a key it knows with the run it has, whatever the request says now, so each
 * request has its own, and keeps it when it goes again.
 */
function keyFor(subject: Subject, request: RunRequest): string {
  if (subject.kind === "draft") {
    if (!subject.sent || !same(subject.sent.request, request)) {
      const key = `draft-${crypto.getRandomValues(new Uint32Array(4)).join("-")}`;
      subject.sent = { request, key };
    }
    return subject.sent.key;
  }
  const { sendsAs, sent } = subject;
  const at = sent.findIndex((held) => same(held, request));
  return `${sendsAs}-${at < 0 ? sent.push(request) - 1 : at}`;
}

/** What a person set for one workflow, never a default. */
interface Setup {
  /** Only what `heldText` returns. */
  readonly inputs: Map<string, string>;
  /** The models picked, by the row they were picked in. A row at its default is not here. */
  readonly picked: Map<SessionsKey, ModelChoice>;
  /** The roles whose steps have a row each. */
  readonly byStep: Set<string>;
  /**
   * `picked` as a request says it. Kept because only a report says which rows there are, and a
   * request goes out before the report of its workflow comes back.
   */
  models: ReadonlyArray<ModelPick>;
  readonly answers: Map<string, string>;
  /** Asking at every gate hides the answers and sends none, and keeps them for when it is off. */
  asksAtEveryGate: boolean;
  readonly limit: OwnLimit;
}

/** The model picker while it is open. */
interface Picking {
  /** The row whose models are on screen, or `null` for the rows. */
  readonly at: Sessions | null;
  readonly picker: OpenPicker;
  /**
   * The effort each row had when the models came on screen, by `keyOf`. A model keeps it, and
   * never the one that came with a model the person passed over.
   */
  readonly efforts: ReadonlyMap<string, string>;
  /** The model last taken here. */
  taken: ModelRef | null;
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
  | {
      readonly kind: "failed";
      readonly run: RunRequest;
      readonly error: DaemonError;
      /** True when the error answered `run.start`, false when it answered preflight. */
      readonly fromStart: boolean;
    };

const NOTHING: Reaction = { send: [], focus: null };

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
  private readonly lists = new ModelLists();
  private picking: Picking | null = null;
  /** What the last runs of a workflow used, the last one asked about. */
  private used: { readonly workflow: string; readonly runs: ReadonlyArray<PastRunUsage> } | null =
    null;
  /** The workflow the `workflow.usage` on its way is about. */
  private readingUsage: string | null = null;

  private open = false;
  private questions = 0;
  /**
   * How many questions were sent before the last lists of models arrived. A report that answers
   * one of them can be from before the daemon had those lists.
   */
  private beforeTheLists = 0;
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
    return new NewRun(target, { kind: "draft", picked: null, sent: null }, "");
  }

  /**
   * The screen that follows `earlier`: a correction of a run that stopped, which starts from its
   * request, or the next request after one that finished. `sendsAs` names it to the daemon, so a
   * start sent again cannot start two runs.
   */
  static following(target: Target, earlier: RunView, sendsAs: string): NewRun {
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
      sendsAs,
      sent: [],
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
    if (!["models", "type", "leave_field"].includes(action.kind)) {
      this.picking = null;
    }
    let focus: Focus | null = null;
    let reads: ReadonlyArray<Call> = [];
    switch (action.kind) {
      case "type":
        this.typeText(action.field, action.text);
        return NOTHING;
      case "start":
        return this.sendStart();
      case "take": {
        const reaction = this.take(action.remedy);
        this.invalidateStaleDraftKey();
        return reaction;
      }
      case "models":
        if (action.action.kind !== "close") {
          const reaction = { send: listModels(this.pickModel(action.action)), focus: null };
          this.invalidateStaleDraftKey();
          return reaction;
        }
        this.picking = null;
        break;
      case "open":
        reads = listModels(this.lists.opened());
        focus = this.firstToWrite();
        break;
      case "leave":
        // Nobody waits for the last answer, and coming back asks again: what stopped the start
        // may be repaired in the place the person went to.
        this.asked = null;
        break;
      case "leave_field":
        break;
      case "open_limit":
        reads = this.readUsage();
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
    this.invalidateStaleDraftKey();
    return { send: [...this.ask(), ...reads], focus };
  }

  /** Editing the request and then undoing the edit still asks for a new run. */
  private invalidateStaleDraftKey(): void {
    if (this.subject.kind !== "draft" || this.subject.sent === null) {
      return;
    }
    const current = this.request();
    if (!same(current, this.subject.sent.request)) {
      this.subject.sent = null;
    }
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
    if (field.kind === "limit") {
      // Going through a field is no choice of what it shows.
      const written = text.trim();
      const limit = written === this.limitText(field.measure) ? null : this.setupToChange()?.limit;
      if (limit) {
        limit[field.measure] = written;
      }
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

  // The models a person picks.

  /** Takes a step inside the model picker. Gives the question about the lists to send. */
  private pickModel(action: Exclude<ModelsAction, { readonly kind: "close" }>): Refresh | null {
    if (action.kind === "open") {
      if (this.rows().length > 0) {
        this.goTo(null);
      }
      return null;
    }
    if (!this.picking) {
      return null;
    }
    switch (action.kind) {
      case "enter":
        this.goTo(action.sessions);
        return null;
      case "back":
        this.goTo(null);
        return null;
      case "choose_by_step": {
        const at = this.at();
        const steps = at?.kind === "of_role" ? this.stepRows(at.role) : [];
        if (at?.kind === "of_role" && steps.length > 1) {
          this.split(at.role, steps);
          this.goTo(null);
        }
        return null;
      }
      case "back_to_defaults": {
        const setup = this.setupToChange();
        if (setup) {
          forgetModels(setup);
        }
        this.goTo(null);
        return null;
      }
      case "picker":
        return this.pickInList(action.action, this.picking);
    }
  }

  /**
   * Shows the models of `sessions`, or the rows when it is `null`. A run with one row has no list
   * of them.
   */
  private goTo(sessions: Sessions | null): void {
    const picker = new OpenPicker(null);
    const efforts = this.rows().flatMap((row): [string, string][] => {
      const effort = this.modelOf(row)?.effort;
      return effort == null ? [] : [[keyOf(row.sessions), effort]];
    });
    this.picking = { at: sessions, picker, efforts: new Map(efforts), taken: null };
    const at = this.at();
    if (at) {
      const rows = this.covered(at);
      const asked = at.kind !== "all" && rows[0] ? this.askedEffort(rows[0].profile) : null;
      picker.wanted = this.shared(rows)?.effort ?? asked;
    }
  }

  /**
   * The row whose models are on screen: the one the person went into, while a report has it, or the
   * only one there is.
   */
  private at(): Sessions | null {
    if (!this.picking) {
      return null;
    }
    const rows = this.rows();
    if (rows.length === 1) {
      return rows[0]?.sessions ?? null;
    }
    const { at } = this.picking;
    const isThere = at?.kind === "all" || rows.some((row) => same(row.sessions, at));
    return isThere ? at : null;
  }

  /** Gives each of `steps` a row of its own, with the model their row had. */
  private split(role: string, steps: ReadonlyArray<Sessions>): void {
    const setup = this.setupToChange();
    if (!setup) {
      return;
    }
    const own = keyOf({ kind: "of_role", role });
    const shared = setup.picked.get(own);
    setup.picked.delete(own);
    setup.byStep.add(role);
    if (shared) {
      for (const step of steps) {
        setup.picked.set(keyOf(step), shared);
      }
    }
    setup.models = this.requestModels();
  }

  /** The rows the one of `role` splits into. Empty when it has no row of its own. */
  private stepRows(role: string): ReadonlyArray<Sessions> {
    const own: Sessions = { kind: "of_role", role };
    const row = this.rows().find(({ sessions }) => same(sessions, own));
    return (row?.seats ?? []).map(({ step }) => ({ kind: "of_step", step: step.path, role }));
  }

  private pickInList(action: PickerAction, picking: Picking): Refresh | null {
    const { picker } = picking;
    const at = this.at();
    if (!at) {
      return null;
    }
    switch (action.kind) {
      case "search":
        picker.searched = action.text;
        return null;
      case "fold_older":
        picker.foldOlder(action.provider);
        return null;
      case "look_for_new":
        return this.lists.lookForNew();
      default: {
        // Where a step lands does not depend on how long ago a list came.
        const taken = picker.taken(action, this.offer(at, 0));
        if (taken?.kind === "model") {
          this.takeModel(at, taken.model, picking);
        } else if (taken) {
          this.takeEffort(at, taken.level, picker);
        }
        return null;
      }
    }
  }

  /**
   * Gives `model` to the rows `at` covers where it can launch, each at the effort the person wants,
   * or at its own when they asked for none. Picking the default of a row again brings back its
   * effort too.
   */
  private takeModel(at: Sessions, model: ModelRef, picking: Picking): void {
    const { picker, efforts } = picking;
    let { wanted } = picker;
    let note: string | null = null;
    const held: Held[] = [];
    for (const row of this.covered(at)) {
      const own = this.ownModel(row.profile);
      if (own && at.kind !== "all" && sameModel(own.model, model)) {
        const inForce = this.modelOf(row);
        if (!inForce || !sameModel(inForce.model, model)) {
          wanted = own.effort ?? this.askedEffort(row.profile);
          held.push({ row, model: own });
        }
        continue;
      }
      if (at.kind === "all" && !this.launchesAll(row, model)) {
        continue;
      }
      const had = efforts.get(keyOf(row.sessions));
      const effort = wanted ?? had ?? this.askedEffort(row.profile);
      const fit = this.lists.fit(model, effort);
      if (fit) {
        note ??= fit.note;
        held.push({ row, model: fit.choice });
      }
    }
    this.holdModels(held);
    picker.wanted = wanted;
    picker.note = note;
    picking.taken = model;
  }

  /** Gives `effort` to the rows `at` covers that have the picked model. */
  private takeEffort(at: Sessions, effort: string, picker: OpenPicker): void {
    const picked = this.pickedIn(at);
    const has = picked && this.lists.levels(picked.model)?.all.includes(effort);
    const held = this.covered(at).flatMap((row): Held[] => {
      const model = this.modelOf(row);
      const isPicked = has && model && sameModel(model.model, picked.model);
      return isPicked ? [{ row, model: { ...model, effort } }] : [];
    });
    this.holdModels(held);
    picker.wanted = effort;
    picker.note = null;
  }

  /** Holds the model of each row, and forgets the ones that are its default. */
  private holdModels(held: ReadonlyArray<Held>): void {
    const setup = this.setupToChange();
    if (!setup) {
      return;
    }
    for (const { row, model } of held) {
      if (same(this.ownModel(row.profile), model)) {
        setup.picked.delete(keyOf(row.sessions));
      } else {
        setup.picked.set(keyOf(row.sessions), model);
      }
    }
    setup.models = this.requestModels();
  }

  /**
   * The models held as a request says them: one pick for each row whose model is not its default,
   * or one for every step when they all have the same.
   */
  private requestModels(): ReadonlyArray<ModelPick> {
    const rows = this.rows();
    const apart = rows.filter(keepsApart);
    const together = rows.filter((row) => !keepsApart(row));
    const one = this.oneForAll(together);
    return [
      ...(one ? [one] : together.flatMap((row) => this.picksOf(row, rows))),
      ...apart.flatMap((row) => this.picksOf(row, rows)),
    ];
  }

  /**
   * The pick that names neither step nor role, when it says what `together` have: every row but
   * those of steps whose reviewers must differ, which that pick leaves alone.
   */
  private oneForAll(together: ReadonlyArray<SessionRow>): ModelPick | null {
    const all = together.map((row) => ({ row, model: this.modelOf(row) }));
    const models = all.flatMap(({ model }) => model ?? []);
    const [first, ...rest] = models;
    if (!first || rest.length === 0 || models.length < all.length) {
      return null;
    }
    const isShared = rest.every((model) => sameModel(model.model, first.model));
    const isChanged = together.some((row) => this.picked(row) !== null);
    if (!isShared || !isChanged) {
      return null;
    }
    const saysNone = all.every(
      ({ row, model }) => model && this.effortToAsk(row.profile, model) === null,
    );
    if (saysNone) {
      return pickFor(first, null);
    }
    const isLevel = rest.every((model) => model.effort === first.effort);
    return isLevel ? pickFor(first, first.effort) : null;
  }

  /**
   * The picks that say the model of `row`, or none when it is the default. A pick for a role
   * reaches every session the workflow gives it, so while another row of the role keeps its
   * default the pick names each session of this one.
   */
  private picksOf(row: SessionRow, rows: ReadonlyArray<SessionRow>): ReadonlyArray<ModelPick> {
    const model = this.picked(row);
    if (!model) {
      return [];
    }
    const { sessions, requested, seats } = row;
    const effort = this.effortToAsk(row.profile, model);
    const steps = seats.map(({ step }) => step.path);
    const reachesAnother = rows.some(
      (other) =>
        !same(other.sessions, sessions) &&
        other.requested === requested &&
        this.picked(other) === null &&
        (sessions.kind === "of_role" || other.seats.some(({ step }) => steps.includes(step.path))),
    );
    const names: Pick<ModelPick, "step" | "role">[] = reachesAnother
      ? []
      : sessions.kind === "of_role"
        ? [{ role: sessions.role }]
        : sessions.kind === "of_step"
          ? [{ step: sessions.step, role: sessions.role }]
          : [];
    const each = seats.map(({ step, seat }) => ({ step: step.path, role: seat.role }));
    return (names.length > 0 ? names : each).flatMap((of) => pickFor(model, effort, of) ?? []);
  }

  /**
   * The effort of `choice` when a pick has to say it: when the daemon would choose another by
   * itself, which is the level `profile` asks for if the model has it, else the model's own.
   */
  private effortToAsk(profile: string, choice: ModelChoice): string | null {
    const model = this.lists.model(choice.model);
    const isChosen = model && effortFor(model, this.askedEffort(profile)) === choice.effort;
    return isChosen ? null : choice.effort;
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
        return { send: run ? [this.question(run, true)] : [], focus: null };
      }
      case "use_model":
        this.replaceStopped(remedy.model);
        break;
      case "repeat_commit":
        this.startsFrom = this.baseOfTheStoppedRun() ?? this.startsFrom;
        return this.sendStart();
      case "clear_models_and_decisions": {
        const setup = this.setupToChange();
        if (setup) {
          forgetModels(setup);
          setup.answers.clear();
          setup.asksAtEveryGate = false;
        }
        break;
      }
    }
    return { send: this.ask(), focus: this.firstToWrite() };
  }

  /**
   * Gives `model` to every step whose own cannot launch, and to no other: a row stopped in some of
   * its steps alone is split first.
   */
  private replaceStopped(model: ModelChoice): void {
    for (const row of this.rows()) {
      const stopped = row.seats.filter((at) => this.stopAt(row, at) !== null).length;
      if (stopped > 0 && stopped < row.seats.length) {
        this.split(row.requested, this.stepRows(row.requested));
      }
    }
    const isListed = this.lists.model(model.model) !== null;
    const stopped = this.rows().filter((row) => this.stopOf(row) !== null);
    this.holdModels(
      stopped.map((row) => {
        const fit = isListed ? this.lists.fit(model.model, this.askedEffort(row.profile)) : null;
        return { row, model: fit?.choice ?? model };
      }),
    );
  }

  /**
   * Sends the start, or says why there is nothing to send yet. A correction asks first: only an
   * answer says whether its commit holds the fix, and an earlier one may be old.
   */
  private sendStart(): Reaction {
    const run = this.request();
    if (!run) {
      return { send: [], focus: this.firstWayOut() };
    }
    if (!this.firstUnfilled() && this.stoppedCommit() !== null) {
      this.start = { kind: "asking", run };
      return { send: [this.question(run, false)], focus: null };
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
    const idempotency_key = keyFor(this.subject, run);
    const follows = earlier ? { follows: earlier.run } : {};
    // The branch can move before the daemon has the start, so a correction names the commit it
    // checked.
    const base = this.stoppedCommit() === null ? run.base : this.lastAnswer()?.report.base_sha;
    return {
      send: [
        {
          kind: "start",
          params: { ...run, ...follows, idempotency_key, base, return_after_commit: true },
        },
      ],
      focus: null,
    };
  }

  // What the run may use.

  /** The question about what the last runs of the workflow used, unless one is on its way. */
  private readUsage(): ReadonlyArray<Call> {
    const workflow = this.workflow();
    if (workflow === null || this.readingUsage === workflow) {
      return [];
    }
    this.readingUsage = workflow;
    const { project } = this.target;
    return [{ kind: "read_usage", params: { ...(project ? { project } : {}), workflow } }];
  }

  /** What the field of `measure` shows: what the person typed, else the amount in force. */
  private limitText(measure: Measure): string {
    const own = this.typed({ kind: "limit", measure }) ?? this.setup()?.limit[measure];
    if (own !== undefined) {
      return own;
    }
    const answer = this.lastAnswer();
    // An answer about an amount the person wrote does not say what is configured.
    const isConfigured = answer !== null && answer.run.limit?.[measure] == null;
    return (isConfigured && amountIn(answer.report.execution?.limit ?? {}, measure)) || "";
  }

  /** Whether `judged` has what the field of `measure` holds. */
  private judgedLimit(judged: RunRequest, measure: Measure): boolean {
    const typed = this.typed({ kind: "limit", measure })?.trim();
    const own = typed ?? this.setup()?.limit[measure];
    return (own === undefined ? null : asWritten(own)) === (judged.limit?.[measure] ?? null);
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
    this.invalidateStaleDraftKey();
    if (this.isStarting()) {
      return NOTHING;
    }
    const moved = this.open && this.workflow() !== onScreen;
    return { send: this.ask(), focus: moved ? this.firstToWrite() : null };
  }

  /**
   * The lists of models that answer the `provider.models` sent with `refresh`. The daemon may now
   * know the version of an agent profile of this run that the last report did not, so it is asked again. A
   * report still on its way is compared with them when it lands.
   */
  modelsListed(refresh: Refresh, lists: ReadonlyArray<ProviderModelsView>): Reaction {
    const next = this.lists.listed(refresh, lists);
    this.beforeTheLists = this.questions;
    return { send: [...this.askIfBehind(), ...listModels(next)], focus: null };
  }

  /** The `provider.models` sent with `refresh` got an error. The picker keeps what it has. */
  modelsUnlisted(refresh: Refresh): void {
    this.lists.unanswered(refresh);
  }

  /** The answer to the `workflow.usage` about `workflow`. */
  usageRead(workflow: string, { runs }: WorkflowUsageView): void {
    this.usageUnread(workflow);
    this.used = { workflow, runs };
  }

  /**
   * The `workflow.usage` about `workflow` got an error. What was read stays, and opening the limit
   * asks again.
   */
  usageUnread(workflow: string): void {
    if (this.readingUsage === workflow) {
      this.readingUsage = null;
    }
  }

  /** The question once more, when the last report is behind the lists. */
  private askIfBehind(): ReadonlyArray<Call> {
    const asks = this.open && !this.isStarting() && this.reportIsBehind();
    const run = asks ? this.request() : null;
    return run ? [this.question(run, false)] : [];
  }

  /** Whether the lists say another version than the last report for an agent profile this run uses. */
  private reportIsBehind(): boolean {
    return this.rows().some((row) => {
      const profile = this.declared(row.profile);
      const list = profile && this.lists.of(profile.provider);
      const today = list && standsForToday(profile.rule, list);
      return today != null && profile?.model?.id !== today.id;
    });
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

  /**
   * The report that answers `question`. One that answers an older question changes nothing. One
   * asked for before the last lists of models arrived, and behind them, is asked for once more. The
   * next is taken as it comes, so a version the daemon does not give is no reason to ask for ever.
   */
  checked(question: Question, report: PreflightReport): Reaction {
    const asked = this.asked;
    if (asked?.question !== question) {
      return NOTHING;
    }
    const before = asked.again ? (this.answer?.report.issues ?? []) : [];
    const confirmed = before.filter((issue) => report.issues.some((other) => same(other, issue)));
    this.learnWhereItStarts(asked.run, report);
    this.answer = { run: asked.run, report, confirmed };
    if (this.start.kind === "asking") {
      return this.startOrStop(this.start.run);
    }
    return question <= this.beforeTheLists ? { send: this.askIfBehind(), focus: null } : NOTHING;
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
    this.start = { kind: "failed", run: this.start.run, error, fromStart: false };
    return { send: [], focus: this.firstWayOut() };
  }

  /**
   * What of `warnings`, which the answer to a start carries, the screen has not said. The page of
   * the run says those.
   */
  notShown(warnings: readonly string[]): string[] {
    const shown = this.report()?.warnings ?? [];
    return warnings.filter((warning) => !shown.includes(warning));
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
    if (this.subject.kind === "draft") {
      this.subject.sent = null;
    }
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
      this.start = { kind: "failed", run, error, fromStart: true };
      return { send: [], focus: this.firstWayOut() };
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
        return { send: [], focus: { kind: "field", field } };
      }
    }
    return { send: [], focus: this.firstWayOut() };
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
    const limit = limitToAsk(setup.limit);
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
      ...(setup.models.length ? { models: [...setup.models] } : {}),
      ...(limit ? { limit } : {}),
    };
  }

  /** The question about what is held, unless nobody is on the screen or it is the last asked. */
  private ask(): ReadonlyArray<Call> {
    const run = this.open ? this.request() : null;
    return run && !(this.asked && same(this.asked.run, run)) ? [this.question(run, false)] : [];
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
    if (field.kind === "limit") {
      return (typed?.trim() ?? this.setup()?.limit[field.measure]) || null;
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
      case "missing_agent_profiles":
      case "policy_denied":
      case "gateway_unavailable":
        return same(judged.models, run.models);
      case "override_invalid":
        return same(judged.models, run.models) && same(judged.gates, run.gates);
      case "limit_invalid":
        return this.judgedLimit(judged, issue.kind.measure);
      case "base_ref_invalid":
        return judged.base === run.base;
      case "project_not_initialized":
      case "config_invalid":
      case "missing_commands":
      case "workflow_not_found":
      case "workflow_invalid":
      case "parallel_runs_cap":
        return true;
    }
  }

  /**
   * The field an issue names; `null` for one about anything else, and for an input the screen has
   * no field for.
   */
  private fieldNamed({ kind }: PreflightIssue): Field | null {
    if (kind.code === "limit_invalid") {
      return { kind: "limit", measure: kind.measure };
    }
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

  /** The profile `name` of the project, or `null` when its configuration declares none. */
  private declared(name: string): ExecutionAgentProfile | null {
    return this.plan()?.agent_profiles.find((profile) => profile.name === name) ?? null;
  }

  private profileLabel(row: SessionRow): AgentProfileLabel | null {
    const profile = this.declared(row.profile);
    if (!profile) return null;
    const binding = row.seats[0]?.seat.binding;
    const name =
      profile.workflow_role ?? (binding?.source === "workflow" ? binding.role : profile.name);
    return { name, icon: profile.icon, binding };
  }

  private provider(id: string): ExecutionProvider | null {
    return this.plan()?.providers.find((provider) => provider.id === id) ?? null;
  }

  /** The model `profile` has while nobody picks another, or `null` when nobody declares it. */
  private ownModel(profile: string): ModelChoice | null {
    const declared = this.declared(profile);
    if (!declared) {
      return null;
    }
    const { provider, model, rule, effort } = declared;
    if (model) {
      return choiceOfExact(model);
    }
    const { cli } = this.lists.of(provider) ?? this.provider(provider) ?? {};
    return {
      model: { provider, id: null },
      cli: cli ?? null,
      name: rule,
      effort: effort ?? null,
    };
  }

  private askedEffort(profile: string): string | null {
    return this.declared(profile)?.effort ?? null;
  }

  /** The model a person picked for `row`. */
  private picked({ sessions }: SessionRow): ModelChoice | null {
    return this.setup()?.picked.get(keyOf(sessions)) ?? null;
  }

  /** The model `row` runs with. `null` when its profile is not declared and nobody picked one. */
  private modelOf(row: SessionRow): ModelChoice | null {
    return this.picked(row) ?? this.ownModel(row.profile);
  }

  /**
   * Group sessions by requested role in first-use order. A person can split a role by step.
   * A review that requires different models needs its own row when the role also does ordinary
   * work. Repeated reviewers get a row each, even when they use the same profile.
   */
  private rows(): ReadonlyArray<SessionRow> {
    const roles = new Map<string, Seated[]>();
    for (const step of this.steps()) {
      const seen = new Set<string>();
      for (const [at, seat] of step.seats.entries()) {
        const requested =
          seat.binding?.role ??
          this.declared(seat.agent_profile)?.workflow_role ??
          seat.agent_profile;
        const seats = roles.get(requested) ?? [];
        seats.push({ step, seat, at, first: !seen.has(requested) });
        seen.add(requested);
        roles.set(requested, seats);
      }
    }
    return [...roles].flatMap(([requested, seats]) => this.rowsOf(requested, seats));
  }

  private rowsOf(requested: string, seats: ReadonlyArray<Seated>): ReadonlyArray<SessionRow> {
    const byStep = this.setup()?.byStep.has(requested);
    const own = seats.filter(({ first }) => first);
    const works = own.some((at) => !mustDiffer(at));
    const rows: SessionRow[] = [];
    for (const at of own) {
      const { path: step } = at.step;
      const sessions: Sessions =
        byStep || (works && mustDiffer(at))
          ? { kind: "of_step", step, role: requested }
          : { kind: "of_role", role: requested };
      const shared = rows.find((row) => same(row.sessions, sessions));
      if (shared) {
        shared.seats.push(at);
      } else {
        rows.push({ sessions, requested, profile: at.seat.agent_profile, seats: [at] });
      }
    }
    const others = seats.filter(({ first }) => !first);
    return [
      ...rows,
      ...others.map((at): SessionRow => {
        const { step, seat } = at;
        const sessions: Sessions = { kind: "of_reviewer", step: step.path, reviewRole: seat.role };
        return { sessions, requested, profile: seat.agent_profile, seats: [at] };
      }),
    ];
  }

  /** The rows a pick in `sessions` changes. */
  private covered(sessions: Sessions): ReadonlyArray<SessionRow> {
    return this.rows().filter((row) =>
      sessions.kind === "all" ? !keepsApart(row) : same(row.sessions, sessions),
    );
  }

  /** The model all of `rows` have, at the effort they share. */
  private shared(rows: ReadonlyArray<SessionRow>): ModelChoice | null {
    const [first, ...rest] = rows.map((row) => this.modelOf(row));
    if (!first || !rest.every((model) => model && sameModel(model.model, first.model))) {
      return null;
    }
    const isLevel = rest.every((model) => model?.effort === first.effort);
    return { ...first, effort: isLevel ? first.effort : null };
  }

  /**
   * The model picked in `at`: the one all its rows have, or the one last taken here while every row
   * it launches in has it, since the others keep their own.
   */
  private pickedIn(at: Sessions): ModelChoice | null {
    const rows = this.covered(at);
    const taken = this.picking?.taken;
    const all = this.shared(rows);
    if (all || !taken) return all;
    const some = this.shared(rows.filter((row) => this.launchesAll(row, taken)));
    return some && sameModel(some.model, taken) ? some : null;
  }

  /**
   * Why the session `at` of `row` cannot start, in a few words. A picked model takes the place of
   * the profile's and not of its fallbacks, which still have to launch.
   */
  private stopAt(row: SessionRow, { step }: Seated): string | null {
    const profile = this.declared(row.profile);
    const own = profile && cannotLaunchIn(profile, step);
    const picked = this.picked(row);
    if (!picked) {
      return profile ? own && wordsOfStop(own) : "Not declared";
    }
    const ofProvider = this.provider(picked.model.provider)?.blocked?.[step.loads];
    const stop = ofProvider ?? (own?.code === FALLBACK_CANNOT_LAUNCH ? own : null);
    if (stop) {
      return wordsOfStop(stop);
    }
    return this.lists.refuses(picked.model) ? NOT_ALLOWED : null;
  }

  /** Why a session of `row` cannot start. */
  private stopOf(row: SessionRow): string | null {
    for (const at of row.seats) {
      const stop = this.stopAt(row, at);
      if (stop !== null) {
        return stop;
      }
    }
    return null;
  }

  /** Whether every session of `row` starts on `model`. */
  private launchesAll(row: SessionRow, model: ModelRef): boolean {
    const blocked = this.provider(model.provider)?.blocked;
    return !row.seats.some(({ step }) => blocked?.[step.loads]) && !this.lists.refuses(model);
  }

  /** The other reviewers of the steps of `row` whose models limit the ones it can take. */
  private others(row: SessionRow): ReadonlyArray<OtherReviewer> {
    const beside = this.rows().filter((other) => !same(other.sessions, row.sessions));
    return row.seats.flatMap(({ step }) =>
      beside.flatMap((other): OtherReviewer[] => {
        const seated = other.seats.find((at) => at.step.path === step.path);
        const model = this.modelOf(other);
        return step.distinct && seated && model
          ? [{ role: seated.seat.role, model, mustDifferIn: step.distinct }]
          : [];
      }),
    );
  }

  /** Every provider of the run, and whether the sessions of `rows` start on it. */
  private providersFor(rows: ReadonlyArray<SessionRow>): ReadonlyArray<Provider> {
    return (this.plan()?.providers ?? []).map((provider) => {
      const stop = ({ step }: Seated) => provider.blocked?.[step.loads] ?? null;
      const stops = rows.flatMap((row) => row.seats).flatMap((at) => stop(at) ?? []);
      const [only] = rows;
      const some =
        only && rows.length === 1
          ? only.seats.some((at) => stop(at) === null)
          : rows.some((row) => row.seats.every((at) => stop(at) === null));
      let starts: Starts = STARTS;
      if (stops[0]) {
        starts =
          some && rows.length > 1
            ? { kind: "in_some_steps" }
            : { kind: "no", why: some ? NOT_IN_EVERY_STEP : wordsOfStop(stops[0]) };
      }
      return {
        id: provider.id,
        name: provider.name,
        cli: provider.cli ?? null,
        starts,
        outOfQuotaAt: provider.out_of_quota_at ?? null,
      };
    });
  }

  /** What the models of `at` are picked among. */
  private offer(at: Sessions, now: number): Offer {
    const rows = this.covered(at);
    const row = at.kind === "all" ? undefined : rows[0];
    const own = row && this.ownModel(row.profile);
    const binding = row?.seats[0]?.seat.binding;
    const tag = binding && binding.source !== "workflow" ? "Assigned model" : WORKFLOW_DEFAULT;
    return new Offer({
      lists: this.lists,
      providers: this.providersFor(rows),
      others: row ? this.others(row) : [],
      picked: this.pickedIn(at),
      tagged: own ? { choice: own, tag } : null,
      now,
    });
  }

  /**
   * A model that can take the place of the ones that cannot launch in every step they stop: the one
   * of the first profile of the project that can, else the first a provider offers. `null` when no
   * pick is sure to start the run: what stops it is a fallback, which a pick leaves as it is, or the
   * report leaves out steps that may be stopped too.
   */
  private wayAround(): Remedy | null {
    const plan = this.plan();
    const stopped = this.rows().flatMap((row) =>
      row.seats.filter((at) => this.stopAt(row, at) !== null).map(({ step }) => ({ row, step })),
    );
    if (!plan || plan.truncated || stopped.length === 0) {
      return null;
    }
    const blocks = (profile: ExecutionAgentProfile | null, step: ExecutionStep) =>
      profile ? cannotLaunchIn(profile, step) : null;
    if (
      stopped.some(
        ({ row, step }) =>
          blocks(this.declared(row.profile), step)?.code === FALLBACK_CANNOT_LAUNCH,
      )
    ) {
      return null;
    }
    const offer = new Offer({
      lists: this.lists,
      providers: this.providersFor(this.covered(EVERY_STEP)),
      others: stopped.flatMap(({ row }) => this.others(row)),
      now: 0,
    });
    const launches = ({ model, cli }: ModelChoice) => {
      const provider = this.provider(model.provider);
      return (
        provider !== null &&
        !stopped.some(({ step }) => provider.blocked?.[step.loads]) &&
        offer.forbids(model, cli) === null
      );
    };
    const ofAgentProfiles = plan.agent_profiles
      .filter((profile) => stopped.every(({ step }) => blocks(profile, step) === null))
      .flatMap(({ model }) => (model ? choiceOfExact(model) : []));
    const ofProviders = plan.providers
      .flatMap(({ id }) => this.lists.modelsToTry(id))
      .flatMap((model) => this.lists.fit(model, null)?.choice ?? []);
    const model = [...ofAgentProfiles, ...ofProviders].find(launches);
    return model ? { kind: "use_model", model } : null;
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
    switch (issue.kind.code) {
      case "input_missing":
        return this.wordsForMissing(field);
      case "limit_invalid":
        // A person who wrote no amount wants to know how one is written.
        return `${sentence(issue.message)} ${sentence(issue.fix)}`;
      default:
        return issue.message;
    }
  }

  private wordsForMissing(field: Field): string {
    if (field.kind !== "input") {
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
            ...pillOf("workflow", workflow, false, false),
            opens: this.subject.kind === "draft",
          };
    return [
      first,
      this.modelPill(),
      this.decisionsPill(),
      this.optionsPill(),
      this.limitPill(),
    ].filter((pill) => pill !== null);
  }

  private modelPill(): Pill | null {
    const rows = this.rows();
    if (rows.length === 0) {
      return null;
    }
    // The model a person thinks of as the run's: the one of the row with most steps that have one
    // session. A step with several is a review, which changes nothing.
    const works = (row: SessionRow) =>
      row.seats.filter(({ step }) => step.seats.length === 1).length;
    const most = Math.max(...rows.map(works));
    const widest = rows.find((row) => works(row) === most);
    const used = rows.flatMap((row) => this.modelOf(row) ?? []);
    const main = (widest && this.modelOf(widest)) ?? used[0];
    const changed = rows.some((row) => this.picked(row) !== null);
    const stopped = rows.some((row) => this.stopOf(row) !== null);
    if (!main) {
      return pillOf("model", CHOOSE_A_MODEL, changed, stopped);
    }
    const marks = [...new Set([main, ...used].flatMap(({ cli }) => cli ?? []))];
    const models = new Set(used.map(({ model, name }) => JSON.stringify([model, name])));
    if (models.size > 1) {
      const label = `${main.name} and ${models.size - 1} more`;
      return { ...pillOf("model", label, changed, stopped), marks };
    }
    const isLevel = used.every(({ effort }) => effort === main.effort);
    const shown = { ...main, effort: isLevel ? main.effort : null };
    const provider = this.offer(EVERY_STEP, 0).providerName(main);
    return {
      ...pillOf("model", modelWords(shown), changed, stopped),
      marks,
      spoken: `${PILL_NAMES.model}: ${spokenModel(shown, provider)}`,
    };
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

  /** The control of the limit. A workflow with no agents uses nothing, so it has none. */
  private limitPill(): Pill | null {
    const plan = this.planWithAgents();
    if (!plan) {
      return null;
    }
    const wrong = MEASURES.some((measure) => this.wordsAt({ kind: "limit", measure }) !== null);
    const own = this.setup()?.limit ?? {};
    const changed = MEASURES.some((measure) => own[measure] !== undefined);
    if (wrong) {
      return { ...pillOf("limit", PILL_NAMES.limit, changed, wrong), spoken: PILL_NAMES.limit };
    }
    return {
      ...pillOf("limit", limitLabel(plan.limit ?? {}), changed, wrong),
      spoken: `${PILL_NAMES.limit}: ${limitSpoken(plan)}`,
    };
  }

  /** The plan of the last report, for a workflow with agents: any other uses nothing. */
  private planWithAgents(): ExecutionPlan | null {
    const plan = this.plan();
    return plan && plan.steps.length > 0 ? plan : null;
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
    const failure = this.failedError();
    if (failure) {
      say(sentence(failure.problem), failure.fix ? sentence(failure.fix) : "");
      if (failure.technical.rule === "agent_profile_binding") {
        offer({ at: "elsewhere", action: { kind: "edit_execution", scope: "project" } });
      }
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
    const setup = this.setup();
    if (has("override_invalid") && setup && chooses(setup)) {
      offerHere({ kind: "clear_models_and_decisions" });
    }
    return says.length > 0 ? { says, waysOut } : null;
  }

  /**
   * Structured error presentation for the last failed start when the current request matches what
   * failed.
   */
  failedError(): PresentedError | null {
    if (this.start.kind === "failed" && same(this.request(), this.start.run)) {
      return this.start.fromStart
        ? presentStartError(this.start.error)
        : presentError(this.start.error);
    }
    return null;
  }

  /** The name people know `provider` by, when this run can use it. */
  private providerCalled(provider: string): string {
    return this.provider(provider)?.name ?? provider;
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
   * the provider of a model in use ran out of quota lately and what takes over if it still has none,
   * that the picker leaves out some of the steps, and what the report warns of.
   */
  warnings(now: number): ReadonlyArray<string> {
    const plan = this.plan();
    const ranOut = (plan?.providers ?? []).flatMap(({ id, name, out_of_quota_at: at }) => {
      const next = at == null ? null : this.afterQuota(id);
      return at == null || next === null
        ? []
        : [`${name} ran out of quota ${timeAgo(at, now)}. If it still has none, ${next}.`];
    });
    const leftOut = plan?.truncated ? [STEPS_LEFT_OUT] : [];
    return [...new Set([...ranOut, ...leftOut, ...(this.report()?.warnings ?? [])])];
  }

  /** The plans that are nearly used and limit a model of the run, as they stand at `now`. */
  lowPlans(now: number): LowPlans | null {
    const answer = this.lastAnswer();
    // Another model may not be under the plan, and nobody said yet.
    if (!answer || !same(this.setup()?.models ?? [], answer.run.models ?? [])) {
      return null;
    }
    const workflow = this.workflow();
    const ran = this.recent.some((run) => run.workflow === workflow);
    return lowPlans(answer.report.execution?.low_quotas ?? [], now, ran);
  }

  /**
   * What the steps on `provider` do when it has no quota: `sort goes on with GPT 6.2 Sol`. `null`
   * when no step can start on it.
   */
  private afterQuota(provider: string): string | null {
    const next = new Map<string | null, string[]>();
    for (const row of this.rows()) {
      if (this.modelOf(row)?.model.provider !== provider || this.stopOf(row) !== null) {
        continue;
      }
      const model = this.takesOver(row);
      next.set(model, [...(next.get(model) ?? []), ...stepsOf(row)]);
    }
    const words = [...next].map(([model, steps]) => {
      if (model !== null) {
        return `${listed(steps)} ${steps.length === 1 ? "goes" : "go"} on with ${model}`;
      }
      return next.size > 1
        ? `the run stops at ${listed(steps)} and asks you`
        : "the run stops and asks you";
    });
    return words.join("; ") || null;
  }

  /**
   * The name of the model that takes over from the one of `row` when its account has no quota: the
   * first one in the list of its profile whose own account has. Reviewers that must differ have none.
   */
  private takesOver(row: SessionRow): string | null {
    if (keepsApart(row)) {
      return null;
    }
    const used = this.modelOf(row)?.model.provider;
    const next = (this.declared(row.profile)?.fallback ?? [])
      .flatMap((entry) => this.goesOn(entry) ?? [])
      .find(
        ({ provider }) => provider !== used && this.provider(provider)?.out_of_quota_at == null,
      );
    return next ? (next.model?.name ?? next.rule) : null;
  }

  /** Resolve a fallback to its profile or inline model. An undeclared profile has no target. */
  private goesOn(
    next: ExecutionFallback,
  ): Pick<ExecutionAgentProfile, "provider" | "model" | "rule"> | null {
    return next.kind === "agent_profile" ? this.declared(next.name) : next;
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

  modelPicker(now: number): ModelPicker | null {
    const rows = this.rows();
    if (!this.picking || rows.length === 0) {
      return null;
    }
    const at = this.at();
    if (!at) {
      return { kind: "steps", ...this.stepsView(rows, now) };
    }
    const { picker } = this.picking;
    const offer = this.offer(at, now);
    const sections = picker.sections(offer);
    const row = rows.find(({ sessions }) => same(sessions, at));
    const profile = row && this.profileLabel(row);
    const several = rows.length > 1;
    const title = row ? (several ? labelOf(row) : PILL_NAMES.model) : ALL_STEPS;
    const nothingPicked =
      row && !profile
        ? `The configuration declares no agent profile ${row.requested}. Pick a model for this run.`
        : "Pick a model to use it in every step.";
    return {
      kind: "models",
      title,
      profile: profile ?? null,
      goesBack: several,
      byStep: at.kind === "of_role" && (row?.seats.length ?? 0) > 1,
      models: {
        search: picker.searched,
        sections,
        noMatch: picker.noMatch(sections),
        dock: picker.dock(offer, nothingPicked),
        footer: this.lists.footer(MODELS_SCOPE, now),
      },
    };
  }

  /** A role's model follows the picks in the box even before the next report comes back. */
  rolePreview(): readonly StepRow[] {
    return this.rows()
      .filter((row) => row.seats[0]?.seat.binding)
      .map((row) => this.stepRow(row));
  }

  private stepRow(row: SessionRow): StepRow {
    const model = this.modelOf(row);
    return {
      sessions: row.sessions,
      profile: this.profileLabel(row),
      label: labelOf(row),
      model,
      reads: model ? modelWords(model) : CHOOSE_A_MODEL,
      changed: this.picked(row) !== null,
      stop: this.stopOf(row),
    };
  }

  private stepsView(rows: ReadonlyArray<SessionRow>, now: number): StepModels {
    const changed = rows.some((row) => this.picked(row) !== null);
    const together = this.covered(EVERY_STEP);
    const model = this.shared(together);
    const all: StepRow | null =
      together.length > 1
        ? {
            sessions: EVERY_STEP,
            profile: null,
            label: ALL_STEPS,
            model,
            reads: model ? modelWords(model) : CHOOSE_ONE_FOR_ALL,
            changed: changed && model !== null,
            stop: null,
          }
        : null;
    return {
      all,
      rows: rows.map((row) => this.stepRow(row)),
      keep: all && keepTheirOwn(rows),
      backToDefaults: changed || (this.setup()?.byStep.size ?? 0) > 0,
      footer: this.lists.footer(MODELS_SCOPE, now),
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

  /** The fields of the limit and what stands beside them. `null` while no pill opens it. */
  limitPicker(): LimitPicker | null {
    const plan = this.planWithAgents();
    const answer = this.lastAnswer();
    if (!plan || !answer) {
      return null;
    }
    const workflow = this.workflow();
    const used = this.used?.workflow === workflow ? this.used : null;
    return {
      title: LIMIT_FOR_THIS_RUN,
      fields: MEASURES.map((measure) => {
        const isOwn = answer.run.limit?.[measure] != null;
        const isJudged = this.judgedLimit(answer.run, measure);
        return limitField({
          measure,
          text: this.limitText(measure),
          setBy: isJudged ? limitSetBy(plan, measure, isOwn) : null,
          words: this.wordsAt({ kind: "limit", measure }),
        });
      }),
      past: used && pastRuns(used.workflow, used.runs, plan.limit ?? {}),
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
  /**
   * The CLIs of the providers in use, for their marks before the label: the one of the main model
   * first. Empty on every pill but the model's.
   */
  readonly marks: ReadonlyArray<KnownCli>;
  /** What a reader who sees no mark is told: `Model: Opus 5.6, High effort, Claude Code`. */
  readonly spoken: string;
  readonly state: PillState;
  /** Whether it opens a picker. The workflow of a correction does not change. */
  readonly opens: boolean;
}

export type PillKind = "workflow" | "model" | "decisions" | "limit" | "options";

/** What a reader who does not see the pill's icon is told it is. */
export const PILL_NAMES: Readonly<Record<PillKind, string>> = {
  workflow: "Workflow",
  model: "Model",
  decisions: "Decisions",
  limit: "Limit",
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

/** The model picker while it is open. */
export type ModelPicker =
  /** Every row of the run with its model, for a run with more than one. */
  | ({ readonly kind: "steps" } & StepModels)
  /** The models of the row the person went into. */
  | ({ readonly kind: "models" } & RowModels);

/** The rows of a run and the model of each. */
export interface StepModels {
  /** `ALL_STEPS`, over the others. `null` when it would be for one row. */
  readonly all: StepRow | null;
  readonly rows: ReadonlyArray<StepRow>;
  /** Which steps `all` leaves as they are, and why. */
  readonly keep: string | null;
  /**
   * Whether `BACK_TO_DEFAULTS` has something to undo. It takes the place of the footer's
   * `checked`.
   */
  readonly backToDefaults: boolean;
  readonly footer: Footer;
}

/** Some sessions of a run and their model. */
export interface StepRow {
  /** What an `enter` takes. */
  readonly sessions: Sessions;
  /** A pick for all steps has no single profile. */
  readonly profile: AgentProfileLabel | null;
  /** Their steps: `plan, implement`, `review, second reviewer`. */
  readonly label: string;
  /** `null` when the steps differ, or nobody chose one. */
  readonly model: ModelChoice | null;
  /** The model as it reads: `Opus 5.6 · High`, `CHOOSE_ONE_FOR_ALL` or `CHOOSE_A_MODEL`. */
  readonly reads: string;
  readonly changed: boolean;
  /** Why it cannot start, in a few words: `Not installed`. */
  readonly stop: string | null;
}

/** The models one row can take. */
export interface RowModels {
  /** `Model` for a run with one row, else the row's label. */
  readonly title: string;
  readonly profile: StepRow["profile"];
  /** Whether there are rows to go back to. */
  readonly goesBack: boolean;
  /** Whether `CHOOSE_BY_STEP` is offered. */
  readonly byStep: boolean;
  readonly models: ModelsView;
}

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

const NO_STEPS: ExecutionPlan = { steps: [], agent_profiles: [], providers: [], truncated: false };

/** One session of a step. */
interface Seated {
  readonly step: ExecutionStep;
  readonly seat: ExecutionSeat;
  /** Its place among the sessions of the step. */
  readonly at: number;
  /** The first reviewer under this requested name uses its shared row. */
  readonly first: boolean;
}

/** The sessions one model is picked for, all on one profile. */
interface SessionRow {
  readonly sessions: Sessions;
  /** The name a pick addresses, even when another role uses the same profile. */
  readonly requested: string;
  /** Key in the plan. A workflow default has a private one. */
  readonly profile: string;
  readonly seats: Seated[];
}

/** A model to hold for a row. */
interface Held {
  readonly row: SessionRow;
  readonly model: ModelChoice;
}

/** `Sessions` as the key of a map. */
type SessionsKey = string;

function keyOf(sessions: Sessions): SessionsKey {
  return JSON.stringify(sessions);
}

/** Whether it reviews beside others that must not share its model or its provider. */
function mustDiffer({ step }: Seated): boolean {
  return step.distinct != null;
}

/** Whether a model for all steps leaves `row` as it is: the reviewers of its steps must differ. */
function keepsApart({ seats }: SessionRow): boolean {
  return seats.some(mustDiffer);
}

function stepsOf({ seats }: SessionRow): ReadonlyArray<string> {
  return seats.map(({ step }) => step.path);
}

/** The steps of `row`, and which reviewer it is when it is not the first of them all. */
function labelOf(row: SessionRow): string {
  const steps = stepsOf(row);
  const places = row.seats.map(({ at }) => (at > 0 ? reviewerCalled(at) : null));
  const [first] = places;
  if (places.every((place) => place === first)) {
    return [...steps, ...(first == null ? [] : [first])].join(", ");
  }
  return steps
    .map((step, at) => (places[at] == null ? step : `${step} (${places[at]})`))
    .join(", ");
}

/** `second reviewer` for the one at 1. */
function reviewerCalled(at: number): string {
  const called = ["first", "second", "third"][at];
  return called === undefined ? `reviewer ${at + 1}` : `${called} reviewer`;
}

/**
 * What a model for all steps leaves as it is, and why: `review keeps its own models: its reviewers
 * must not share one.`
 */
function keepTheirOwn(rows: ReadonlyArray<SessionRow>): string | null {
  const steps = new Set(rows.flatMap(({ seats }) => seats.map(({ step }) => step)));
  const apart = [...steps].filter((step) => step.distinct != null);
  const paths = [...new Set(apart.map((step) => step.path))];
  if (paths.length === 0) {
    return null;
  }
  const shared = apart.some((step) => step.distinct === "provider") ? "a provider" : "one";
  return paths.length === 1
    ? `${listed(paths)} keeps its own models: its reviewers must not share ${shared}.`
    : `${listed(paths)} keep their own models: their reviewers must not share ${shared}.`;
}

/** The pick of `choice` for the sessions `of` names. `null` when no version is known to ask for. */
function pickFor(
  { model }: ModelChoice,
  effort: string | null,
  of: Pick<ModelPick, "step" | "role"> = {},
): ModelPick | null {
  if (model.id === null) {
    return null;
  }
  const asked = effort === null ? {} : { effort };
  return { ...of, provider: model.provider, model: model.id, ...asked };
}

/**
 * The model `rule`, an agent profile's rule in words, stands for in `list` when it follows what the
 * provider says. `null` for a fixed version, which no list changes.
 */
function standsForToday(rule: string, list: ProviderModelsView): Model | null {
  const { default_model, models, provider_name } = list;
  const isIt = ({ id, latest, family }: Model) =>
    rule === `${provider_name} default`
      ? id === default_model
      : latest && rule === `Latest ${family.name}`;
  return models.find(isIt) ?? null;
}

function listModels(refresh: Refresh | null): ReadonlyArray<Call> {
  return refresh === null ? [] : [{ kind: "list_models", refresh }];
}

const YES_OR_NO: ReadonlyArray<Choice> = [
  { value: "true", label: "Yes" },
  { value: "false", label: "No" },
];

function emptySetup(): Setup {
  return {
    inputs: new Map(),
    picked: new Map(),
    byStep: new Set(),
    models: [],
    answers: new Map(),
    asksAtEveryGate: false,
    limit: {},
  };
}

/** Whether a request carries something the way out that clears models and decisions drops. */
function chooses({ models, answers, asksAtEveryGate }: Setup): boolean {
  return models.length > 0 || answers.size > 0 || asksAtEveryGate;
}

function forgetModels(setup: Setup): void {
  setup.picked.clear();
  setup.byStep.clear();
  setup.models = [];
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
  const spoken = `${PILL_NAMES[kind]}: ${label}`;
  return { kind, label, marks: [], spoken, state, opens: true };
}

/** Why no session of `step` starts on `profile`, or `null` when one can. */
function cannotLaunchIn(
  profile: ExecutionAgentProfile,
  step: ExecutionStep,
): LaunchIssueView | null {
  return profile.blocked?.[step.loads] ?? null;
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
  if (remediation.kind === "edit_config" || remediation.kind === "edit_execution") {
    if (remediation.scope !== "project" && remediation.scope !== "person") return null;
  }
  return remediation;
}
