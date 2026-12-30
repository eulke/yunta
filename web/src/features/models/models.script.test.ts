// Runs every case of the model picker's script on the bare models, through what a screen reads and
// calls and nothing else, so a rule that fails here is the model's and not a screen's.
//
// A person step first finds what it takes in what the picker offers, the way a person finds it on
// a screen, and a case no person could take fails.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { describe, expect, it } from "vitest";
import type { ConfigEdit, Refresh } from "../../protocol/generated";
import {
  AgentProfileSettings,
  type AgentProfilesAction,
  FALLBACKS_IN_ORDER,
  type FallbackRow,
  NEW_PROFILE,
  profileNamed,
  RULE_TABS,
  type RuleTab,
  sameAgentProfile,
} from "./agentProfileSettings";
import { modelWords } from "./model";
import type { Dock, Section } from "./modelPicker";
import { NextModel } from "./nextModel";
import {
  actionOf,
  bare,
  changedLists,
  editedAgentProfiles,
  formOf,
  type ListChange,
  type PersonStep,
  PICKER_SCRIPT,
  type PickerCase,
  pickedRows,
  runSteps,
  type SettingsPlace,
  type Step,
  type StoppedRunPlace,
  shownDock,
  shownSection,
  statusesOf,
} from "./pickerScript";

const { now, lists, cases } = PICKER_SCRIPT;

type Asks = NextModel | AgentProfileSettings;

/** A place, with what it asked the daemon as a screen keeps it. */
abstract class Screen<M extends Asks> {
  /** The `provider.models` no `models_asked` step took yet, oldest first. */
  private readonly asked: Refresh[] = [];
  /** The newest one, until it is answered. */
  private listing: Refresh | null = null;

  constructor(
    protected readonly model: M,
    private readonly scriptCase: PickerCase,
  ) {}

  async run() {
    this.ask(this.model.shown());
    await runSteps(this.scriptCase.steps, (step) => this.take(step));
    expect([this.asked, this.listing], "provider.models no step took").toEqual([[], null]);
    this.finish();
  }

  protected ask(refresh: Refresh | null) {
    if (refresh === null) {
      return;
    }
    this.listing = refresh;
    if (this.scriptCase.lists?.by_step) {
      this.asked.push(refresh);
    } else {
      this.list();
    }
  }

  private list(changes?: Record<string, ListChange>) {
    const { listing } = this;
    if (listing === null) {
      throw new Error("no provider.models to answer");
    }
    this.listing = null;
    const answer = changedLists(lists, now, this.scriptCase.lists?.changes, changes);
    this.ask(this.model.modelsListed(listing, answer));
  }

  private take(step: Step) {
    if (step.step === "models_listed") {
      this.list(step.changes);
    } else if (step.step === "models_asked") {
      expect(this.asked.shift()).toBe(step.refresh);
    } else {
      this.step(step);
    }
  }

  protected abstract step(step: Step): void;
  protected finish(): void {}
}

/** Checks what `step` states of an open picker. False when it is not about one. */
function shows<P>(
  step: Step,
  {
    sections,
    noMatch,
    dock,
  }: { sections: ReadonlyArray<Section<P>>; noMatch: string | null; dock: Dock },
): boolean {
  switch (step.step) {
    case "models_show": {
      const { step: _step, ...stated } = step;
      const shown = { sections: sections.map(shownSection), no_match: noMatch };
      expect(bare(shown)).toEqual(bare(stated));
      return true;
    }
    case "picked_model_is":
      expect(pickedRows(sections)).toEqual([{ provider: step.provider, model: step.model }]);
      return true;
    case "dock_shows": {
      const { step: _step, ...stated } = step;
      expect(shownDock(dock)).toEqual(bare(stated));
      return true;
    }
    default:
      return false;
  }
}

class StoppedRun extends Screen<NextModel> {
  constructor(place: StoppedRunPlace, scriptCase: PickerCase) {
    super(new NextModel(place.stopped_on), scriptCase);
    this.model.providersRead(statusesOf(place.stops));
  }

  private picker() {
    const view = this.model.view(now);
    if (!view) {
      throw new Error("the picker is closed");
    }
    return view;
  }

  protected step(step: Step) {
    switch (step.step) {
      case "open_models":
        return this.ask(this.model.open());
      case "close_models":
        return this.model.close();
      case "models_open":
        return expect(this.model.isOpen()).toBe(step.open);
      case "goes_on_with": {
        const choice = this.model.goesOnWith();
        const shown = choice && {
          provider: this.model.providerName(choice),
          model: modelWords(choice),
        };
        return expect(bare(shown ?? {})).toEqual(
          bare({ provider: step.provider, model: step.model }),
        );
      }
      case "pick_sent":
        return expect(this.model.pick()).toEqual(step.pick ?? null);
      case "models_footer_says": {
        const { scope, checked } = this.picker().footer;
        return expect({ scope, checked }).toEqual({ scope: step.scope, checked: step.checked });
      }
      default: {
        const view = this.picker();
        if (shows(step, view)) {
          return;
        }
        this.ask(this.model.act(actionOf(step as PersonStep, view.sections, view.dock)));
        if (step.step === "enter_in_search") {
          this.model.close();
        }
      }
    }
  }
}

/** The profiles of a layer, with its draft as a screen keeps it. */
/** The models a list can take have nothing under them. */
const NO_DOCK: Dock = { about: { kind: "words", text: "" }, effort: { kind: "unsaid" } };

class Settings extends Screen<AgentProfileSettings> {
  private written: Record<string, unknown>;
  /** The edits no `edits_made` step took yet, oldest first. */
  private edits: ConfigEdit[] = [];

  constructor(
    private readonly place: SettingsPlace,
    scriptCase: PickerCase,
    /** Whether the daemon answers each edit with the form of the draft. */
    private readonly answers: boolean,
  ) {
    super(new AgentProfileSettings(place.project ?? null), scriptCase);
    this.written = place.agent_profiles ?? {};
    this.model.formRead(formOf(place, this.written));
    this.model.providersRead(statusesOf(place.stops));
  }

  private act(action: AgentProfilesAction) {
    const { edits, ask } = this.model.act(action);
    if (edits.length > 0) {
      this.edits.push(...edits);
      this.written = editedAgentProfiles(this.written, edits);
      if (this.answers) {
        this.model.formRead(formOf(this.place, this.written));
      }
    }
    this.ask(ask);
  }

  private rule() {
    const view = this.model.openView(now);
    if (view?.kind !== "rule") {
      throw new Error("no rule is open");
    }
    return view;
  }

  private fallbacks() {
    const view = this.model.openView(now);
    if (view?.kind !== "fallbacks") {
      throw new Error("no list of fallbacks is open");
    }
    return view;
  }

  /** The models open under a list of fallbacks. */
  private modelsToAdd() {
    const view = this.model.openView(now);
    return view?.kind === "fallbacks" ? view.models : null;
  }

  private isPicking(): boolean {
    return this.model.openView(now)?.kind === "rule" || this.modelsToAdd() !== null;
  }

  private row(name: string) {
    const row = this.model
      .profiles()
      .find((each) => sameAgentProfile(each.profile, profileNamed(name)));
    if (!row) {
      throw new Error(`the table has no ${name}`);
    }
    return row;
  }

  private placeOf(name: string): number {
    const at = this.fallbacks().entries.findIndex((entry) => entry.name === name);
    expect(at, "the list has the entry").toBeGreaterThanOrEqual(0);
    return at;
  }

  private isAdding(): boolean {
    return this.model.profiles().some(({ profile }) => profile.kind === "new");
  }

  protected step(step: Step) {
    switch (step.step) {
      case "open_models":
        if (step.agent_profile === undefined) {
          expect(this.isAdding(), "an agent profile is being added").toBe(true);
          return this.act({ kind: "open_model", profile: NEW_PROFILE });
        }
        return this.act({ kind: "open_model", profile: this.row(step.agent_profile).profile });
      case "close_models":
        this.rule();
        return this.act({ kind: "close" });
      case "show_tab": {
        const tabs = Object.keys(RULE_TABS) as RuleTab[];
        const tab = tabs.find((each) => RULE_TABS[each] === step.tab);
        if (!tab) {
          throw new Error("no such tab");
        }
        return this.act({ kind: "show_tab", tab });
      }
      case "follow_latest":
        expect(this.rule().followLatest, "it is offered").not.toBeNull();
        return this.act({ kind: "follow_latest" });
      case "open_fallbacks":
        return this.act({ kind: "open_fallbacks", profile: this.row(step.agent_profile).name });
      case "close_fallbacks":
        this.fallbacks();
        return this.act({ kind: "close" });
      case "add_fallback":
        expect(this.fallbacks().others.map(({ name }) => name)).toContain(step.agent_profile);
        return this.act({ kind: "add_fallback", profile: step.agent_profile });
      case "another_model":
        this.fallbacks();
        return this.act({ kind: "another_model" });
      case "move_fallback_up":
      case "move_fallback_down":
      case "remove_fallback":
        return this.act({ kind: step.step, at: this.placeOf(step.entry) });
      case "remove_agent_profile":
        expect(this.row(step.agent_profile).inherited, "another layer writes it").toBe(false);
        return this.act({ kind: "remove_agent_profile", profile: step.agent_profile });
      case "name_agent_profile":
        expect(this.isAdding(), "an agent profile is being added").toBe(true);
        return this.act({ kind: "name_agent_profile", name: step.name });
      case "add_agent_profile":
      case "create_agent_profile":
      case "cancel_agent_profile":
        return this.act({ kind: step.step });
      case "models_open":
        return expect(this.isPicking()).toBe(step.open);
      case "lead_says":
        return expect(this.model.lead()).toBe(step.words);
      case "agent_profiles_show":
        return expect(this.model.profiles().map(shownAgentProfile)).toEqual(
          step.agent_profiles.map(bare),
        );
      case "agent_profile_shows": {
        const { step: _step, ...stated } = step;
        const row = this.model.profiles().find(({ name }) => name === stated.name);
        return expect(row && shownAgentProfile(row)).toEqual(bare(stated));
      }
      case "rule_shows": {
        const { step: _step, ...stated } = step;
        const { title, tab, yaml, followLatest } = this.rule();
        const shown = {
          title,
          tab: RULE_TABS[tab],
          yaml: yaml.map(([key, value]) => `${key}: ${value}`).join(" "),
          follow_latest: followLatest,
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "checked_says":
        return expect(this.rule().checked).toBe(step.words);
      case "fallbacks_show": {
        const { step: _step, ...stated } = step;
        const { title, entries, moves, empty, add, others } = this.fallbacks();
        const shown = {
          title,
          entries: entries.map(shownFallback),
          moves,
          empty,
          add,
          others: others.map(shownFallback),
          foot: FALLBACKS_IN_ORDER,
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "can_save":
        return expect(this.model.canSave()).toBe(step.can);
      case "edits_made": {
        const { edits } = this;
        this.edits = [];
        return expect(edits).toEqual(step.edits);
      }
      default: {
        const models = this.modelsToAdd();
        if (models) {
          if (shows(step, { ...models, dock: NO_DOCK })) {
            return;
          }
          const action = actionOf(step as PersonStep, models.sections, NO_DOCK);
          return this.act({ kind: "fallback_models", action });
        }
        const rule = this.rule();
        if (shows(step, rule)) {
          return;
        }
        this.act({
          kind: "picker",
          action: actionOf(step as PersonStep, rule.sections, rule.dock),
        });
        if (step.step === "enter_in_search") {
          this.act({ kind: "close" });
        }
      }
    }
  }

  protected override finish() {
    expect(this.edits, "edits no step took").toEqual([]);
  }
}

function shownAgentProfile(row: ReturnType<AgentProfileSettings["profiles"]>[number]) {
  const { name, model, fallbacks, inherited, namedBy, problem } = row;
  const state = model?.state;
  return bare({
    name,
    model: model?.label,
    provider: model?.provider,
    today: state?.kind === "today" && state.words,
    newer: state?.kind === "newer_is_out" && state.words,
    fallbacks,
    inherited,
    named_by: namedBy,
    problem,
  });
}

function shownFallback({ kind, name, model, problem }: FallbackRow) {
  return { name: kind === "agent_profile" && name, model: model?.label, problem };
}

describe("the model a stopped run goes on with runs the script", () => {
  it.each(
    cases.flatMap((scriptCase) =>
      "stopped_run" in scriptCase.place
        ? [[scriptCase.name, scriptCase, scriptCase.place.stopped_run] as const]
        : [],
    ),
  )("%s", (_name, scriptCase, place) => new StoppedRun(place, scriptCase).run());
});

// What a person sees is the same before and after the daemon answers with the form of their draft.
describe.each([
  ["before", false],
  ["after", true],
])("the profiles of Settings run the script %s the form of the draft comes", (_when, answers) => {
  it.each(
    cases.flatMap((scriptCase) =>
      "settings" in scriptCase.place
        ? [[scriptCase.name, scriptCase, scriptCase.place.settings] as const]
        : [],
    ),
  )("%s", (_name, scriptCase, place) => new Settings(place, scriptCase, answers).run());
});
