// The model a stopped run goes on with: what the screen of a run, or of a decision about a failed
// session, holds while a person picks one. No RPC, no clock and no painting.
//
// `crates/render/src/next_model.rs` is its twin, and `crates/testkit/data/model_picker_script.json`
// the script that proves both.
//
// It is the way out of a run that cannot go on with the model it has. The run keeps what is done,
// and the pick reaches every session its role has yet to open. The screen says so with
// `From this step on, in this run.` Only a reviewer that must differ from others of its role is
// picked for alone.
//
// The window of a run, `../runs/runWindow`, makes one `NextModel` when the run or a decision says
// `stopped_on`, and calls it in this order:
//
// 1. `shown` when the way on comes on screen, and sends the `provider.models` it gives. The
//    answers go to `modelsListed` and `modelsUnlisted`, and what `provider.status` said, when it
//    answers, to `providersRead`. `pill` is what the control that opens the picker says.
// 2. `open` when the person opens the picker, `view` to paint it, `act` for each thing they do and
//    `close` when they are done.
// 3. `pick` is what `run.resume` or a `retry` of `decision.resolve` carries.
//
// It starts on a model that can run, so a person whose account ran out goes on with one press: the
// one that stopped while nothing says it cannot, else the first one a provider offers that no
// provider refused in this run.

import type {
  AgentProfileIcon,
  KnownCli,
  ModelPick,
  ProviderModelsView,
  ProviderStatusView,
  Refresh,
  RunView,
  StoppedSessionView,
} from "../../protocol/generated";
import { knownCli, modelWords, providerName, spokenModel } from "./model";
import {
  CHOOSE_A_MODEL,
  choiceOf,
  type ModelChoice,
  ModelLists,
  type ModelsView,
  Offer,
  OpenPicker,
  type PickerAction,
  type Provider,
  STARTS,
  sameModel,
  type Taken,
  wordsOfStops,
} from "./modelPicker";
import type { AgentProfileLabel } from "./roleBinding";

/** How far the pick reaches. */
const FROM_HERE_ON = "From this step on, in this run.";
/** The same, when the pick is for one of the reviewers its role gives the step. */
const FOR_THIS_REVIEWER = "For this reviewer, in this run.";
/** The tag of the model the session stopped with. */
const WAS_IN_USE = "Was in use";
const PICK_ONE = "Pick a model to go on with.";

/**
 * What the button says that goes on from a stopped run with the model it had: `Retry` where its
 * step failed or its provider reached a limit, and `Resume` where the stop cut the work.
 */
export function sameModelButton(run: RunView): "Retry" | "Resume" {
  const step = run.stopped_on?.step;
  const visit = run.route.nodes.find((node) => node.path === step)?.visits;
  const failed = run.failures?.some(
    (failure) => failure.node === step && (visit === undefined || visit === failure.visit),
  );
  return failed || run.stop_reason?.kind === "provider_limit" ? "Retry" : "Resume";
}

/** The control that opens the picker, as it reads while the picker is closed. */
export interface ModelPill {
  /** The requested name the retry picks for, even when the last session ran a fallback. */
  readonly role: string;
  readonly icon: AgentProfileIcon | null;
  /** The role's original assignment. A retry can name one reviewer alone. */
  readonly target: (AgentProfileLabel & { reviewer: string | null }) | null;
  /** `GPT 6.2 Sol · Medium`, or `CHOOSE_A_MODEL` while nothing says one that can run. */
  readonly label: string;
  /** The provider of that model, to read after the label where a screen draws no mark. */
  readonly provider: string | null;
  /** The CLI of the mark before the label. `null` for an agent Yunta knows nothing about. */
  readonly cli: KnownCli | null;
  /** What a reader who sees no mark is told: `Model: GPT 6.2 Sol, Medium effort, Codex`. */
  readonly spoken: string;
}

/** The model picker of one stopped session. */
export class NextModel {
  private readonly lists = new ModelLists();
  /** Why no session starts on a provider, in a few words. */
  private stops: ReadonlyMap<string, string> = new Map();
  /** The model the person settled on. */
  private picked: ModelChoice | null = null;
  /** While the picker is open. */
  private picker: OpenPicker | null = null;

  constructor(
    /** The session it is about, to tell whether the run has stopped on another since. */
    readonly stoppedOn: StoppedSessionView,
  ) {}

  /**
   * The way on comes on screen, which has to know who ran out of quota to say a model that can run.
   * Gives the `provider.models` to send.
   */
  shown(): Refresh | null {
    return this.lists.opened();
  }

  /** Opens the picker. Gives the `provider.models` to send. */
  open(): Refresh | null {
    // The effort of a proposal is its model's, which nobody asked for.
    this.picker = new OpenPicker(this.picked?.effort ?? this.effortInUse());
    return this.lists.opened();
  }

  /**
   * Takes a step inside the picker, which does nothing while it is closed. Gives the
   * `provider.models` to send.
   */
  act(action: PickerAction): Refresh | null {
    const { picker } = this;
    if (!picker) {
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
        const taken = picker.taken(action, this.offer(0));
        if (taken) {
          this.take(taken, picker);
        }
        return null;
      }
    }
  }

  /** Closes the picker, which settles on the model it shows. */
  close(): void {
    if (this.picker) {
      this.picker = null;
      this.picked = this.goesOnWith();
    }
  }

  isOpen(): boolean {
    return this.picker !== null;
  }

  /** The lists that answer the `provider.models` sent with `refresh`. Gives the next one to send. */
  modelsListed(refresh: Refresh, lists: ReadonlyArray<ProviderModelsView>): Refresh | null {
    return this.lists.listed(refresh, lists);
  }

  /** The `provider.models` sent with `refresh` got an error. The picker keeps what it has. */
  modelsUnlisted(refresh: Refresh): void {
    this.lists.unanswered(refresh);
  }

  /** The connection dropped with a question on its way, which never gets its answer. */
  connectionDropped(): void {
    this.lists.connectionDropped();
  }

  /**
   * Whether the first answer is on its way. Until it lands nothing says who ran out of quota, so the
   * model that stopped may be one that cannot run.
   */
  waitsForItsLists(): boolean {
    return this.lists.waitsForTheFirst();
  }

  /** What `provider.status` says of the providers of this machine. */
  providersRead(providers: ReadonlyArray<ProviderStatusView>): void {
    this.stops = wordsOfStops(providers);
  }

  /**
   * The model the run goes on with: the one the person settled on, or the one it starts on. `null`
   * when nothing says any that can run.
   */
  goesOnWith(): ModelChoice | null {
    return this.picked ?? this.firstThatCanRun();
  }

  /**
   * Whether the person settled on a model. Until then `goesOnWith` is a proposal, and moves when the
   * lists arrive.
   */
  isSettled(): boolean {
    return this.picked !== null;
  }

  /**
   * Whether the run goes on with the model and the effort it stopped with, for which
   * `sameModelButton` has the word.
   */
  keepsItsModel(): boolean {
    const choice = this.goesOnWith();
    const was = this.inUse();
    if (!choice) return true;
    return was !== null && sameModel(was.model, choice.model) && was.effort === choice.effort;
  }

  /**
   * The model the request to go on asks for. `null` while the run keeps the one it has, and when no
   * version is known to ask for.
   */
  pick(): ModelPick | null {
    const choice = this.keepsItsModel() ? null : this.goesOnWith();
    if (!choice || choice.model.id === null) {
      return null;
    }
    const { role, review_role, step } = this.stoppedOn;
    return {
      // A reviewer pick applies to this step alone. A role pick reaches later steps too.
      ...(review_role == null ? { role } : { step, role: review_role }),
      provider: choice.model.provider,
      model: choice.model.id,
      ...(choice.effort === null ? {} : { effort: choice.effort }),
    };
  }

  /** The name of the provider of `choice`, to say apart from the model. */
  providerName(choice: ModelChoice): string {
    return this.offer(0).providerName(choice);
  }

  pill(run?: RunView | null): ModelPill {
    const { step, role, review_role, icon = null } = this.stoppedOn;
    const seats = run?.route.nodes.find(({ path }) => path === step)?.seats;
    const seat = seats?.find(
      (seat) => seat.binding?.role === role && (review_role == null || review_role === seat.role),
    );
    const target = seat
      ? { name: seat.agent_profile, icon, binding: seat.binding, reviewer: review_role ?? null }
      : null;
    const choice = this.goesOnWith();
    if (!choice) {
      return {
        role,
        icon,
        target,
        label: CHOOSE_A_MODEL,
        provider: null,
        cli: null,
        spoken: CHOOSE_A_MODEL,
      };
    }
    const provider = this.providerName(choice);
    return {
      role,
      icon,
      target,
      label: modelWords(choice),
      provider,
      cli: choice.cli,
      spoken: `Model: ${spokenModel(choice, provider)}`,
    };
  }

  /** The picker, or `null` while it is closed. */
  view(now: number): ModelsView | null {
    const { picker } = this;
    if (!picker) {
      return null;
    }
    const offer = this.offer(now);
    const sections = picker.sections(offer);
    const reach = this.stoppedOn.review_role == null ? FROM_HERE_ON : FOR_THIS_REVIEWER;
    return {
      search: picker.searched,
      sections,
      noMatch: picker.noMatch(sections),
      dock: picker.dock(offer, PICK_ONE),
      footer: this.lists.footer(reach, now),
    };
  }

  private take(taken: Taken, picker: OpenPicker): void {
    const inForce = this.goesOnWith();
    picker.note = null;
    if (taken.kind === "effort") {
      const levels = inForce && this.lists.levels(inForce.model);
      if (inForce && levels?.all.includes(taken.level)) {
        picker.wanted = taken.level;
        this.picked = { ...inForce, effort: taken.level };
      }
      return;
    }
    const was = this.inUse();
    const comesBack = !inForce || !sameModel(inForce.model, taken.model);
    if (was && comesBack && sameModel(was.model, taken.model)) {
      picker.wanted = was.effort;
      this.picked = was;
      return;
    }
    const fit = this.lists.fit(taken.model, picker.wanted);
    if (fit) {
      picker.note = fit.note;
      this.picked = fit.choice;
    }
  }

  /** The model it stopped with. */
  private inUse(): ModelChoice | null {
    return this.stoppedOn.model ? choiceOf(this.stoppedOn.model) : null;
  }

  private effortInUse(): string | null {
    return this.stoppedOn.model?.effort ?? null;
  }

  /**
   * The model it stopped with while it can run, else the first model a provider offers that can, at
   * the effort that was in use.
   */
  private firstThatCanRun(): ModelChoice | null {
    const offer = this.offerOver(null, 0);
    const refused = (this.stoppedOn.refused ?? []).map((model) => choiceOf(model).model);
    const can = ({ model, cli }: ModelChoice) =>
      !this.stops.has(model.provider) &&
      this.lists.of(model.provider)?.out_of_quota_at == null &&
      !refused.some((it) => sameModel(it, model)) &&
      offer.forbids(model, cli) === null;
    const was = this.inUse();
    if (was && can(was)) {
      return was;
    }
    const effort = this.effortInUse();
    for (const { provider } of this.lists.providers()) {
      for (const model of this.lists.modelsToTry(provider)) {
        const fit = this.lists.fit(model, effort);
        if (fit && can(fit.choice)) {
          return fit.choice;
        }
      }
    }
    return null;
  }

  /** What the model is picked among. */
  private offer(now: number): Offer {
    return this.offerOver(this.goesOnWith(), now);
  }

  private offerOver(picked: ModelChoice | null, now: number): Offer {
    const { provider: stopped, model: ran, distinct } = this.stoppedOn;
    const known = (id: string): Provider => {
      const cli = ran?.provider === id ? (ran.cli ?? null) : knownCli(id);
      const why = this.stops.get(id);
      return {
        id,
        name: providerName(id, cli),
        cli,
        starts: why === undefined ? STARTS : { kind: "no", why },
        outOfQuotaAt: null,
      };
    };
    const stops = [...this.stops.keys()].filter((id) => id !== stopped).toSorted();
    const was = this.inUse();
    return new Offer({
      lists: this.lists,
      providers: [stopped, ...stops].map(known),
      others: (distinct?.others ?? []).map((other) => ({
        role: null,
        model: choiceOf(other),
        mustDifferIn: distinct?.by ?? "model",
      })),
      picked,
      tagged: was && { choice: was, tag: WAS_IN_USE },
      now,
    });
  }
}
