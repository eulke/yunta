// A picker of models on a rendered screen, for the suites that run a script on one: what a person
// does in it with their hands, and what it shows in the words the scripts state it.
//
// On a wide screen the hands are on the keys wherever a key does it, and on a narrow one they
// touch, so running a case on both proves the two ways.

import { cleanup, screen, within } from "@testing-library/react";
import type { UserEvent } from "@testing-library/user-event";
import { afterEach, beforeEach, expect, vi } from "vitest";
import { yuntaClient } from "../../protocol/client";
import type { ModelRefresh, ProviderModelsView } from "../../protocol/generated";
import { EFFORT, LOOK_FOR_NEW_MODELS } from "./modelPicker";
import {
  bare,
  type CaseLists,
  changedLists,
  type ListChange,
  type ListsStep,
  PICKER_SCRIPT,
  type PickerCase,
  type PickerStep,
  type SettingsPlace,
  type ShownDock,
  type ShownList,
  type ShownRow,
  type ShownSection,
  statusesOf,
} from "./pickerScript";

/** Keeps the suites of a script at its moment, `now`. */
export function atTheMoment(now: number) {
  beforeEach(() => {
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    vi.useFakeTimers({ toFake: ["Date"], now });
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });
}

/** How a daemon double answers `provider.models` in one case, at once or by the case's steps. */
export class ScriptedLists {
  /** The questions no `models_asked` step took yet, oldest first. */
  private readonly asked: ModelRefresh[] = [];
  /** Answers the newest one. */
  private answer: ((changes?: Record<string, ListChange>) => void) | null = null;

  constructor(
    private readonly bySteps: CaseLists["by_step"],
    /** The lists of the case, with `changes` on top of its own. */
    private readonly lists: (changes?: Record<string, ListChange>) => ProviderModelsView[],
  ) {}

  readonly call = ({ refresh }: Record<string, unknown>): unknown => {
    if (!this.bySteps) return this.lists();
    this.asked.push(refresh as ModelRefresh);
    return new Promise((resolve) => {
      this.answer = (changes) => resolve(this.lists(changes));
    });
  };

  take(step: ListsStep) {
    if (step.step === "models_asked") {
      expect(this.asked.shift()).toBe(step.refresh);
      return;
    }
    const { answer } = this;
    if (!answer) throw new Error("no question about the models to answer");
    this.answer = null;
    answer(step.changes);
  }

  nothingLeft() {
    expect(this.asked, "provider.models no step took").toEqual([]);
  }
}

/** What `provider.models` answers in one case. */
export function listsOf({ lists: own }: PickerCase): ScriptedLists {
  return new ScriptedLists(own?.by_step, (changes) =>
    changedLists(PICKER_SCRIPT.lists, PICKER_SCRIPT.now, own?.changes, changes),
  );
}

/** Answers as the daemon of `scriptCase`, on a machine where `stops` keep sessions from starting. */
export function answerCase(
  scriptCase: PickerCase,
  { stops }: Pick<SettingsPlace, "stops">,
): ScriptedLists {
  const lists = listsOf(scriptCase);
  const answers: Record<string, (params: Record<string, unknown>) => unknown> = {
    "provider.models": lists.call,
    "provider.status": () => statusesOf(stops),
  };
  vi.spyOn(yuntaClient, "call").mockImplementation((async (
    method: string,
    params: Record<string, unknown>,
  ) => answers[method]?.(params)) as typeof yuntaClient.call);
  return lists;
}

export function wordsOf(element: Element | null | undefined): string {
  return (element?.textContent ?? "").replace(/\s+/g, " ").trim();
}

/** What a person reads of the model's `words`: what stands between backticks is painted as code. */
export function asRead(words: string | null | undefined): string | undefined {
  return words?.replaceAll("`", "");
}

function missing(what: string): never {
  throw new Error(`the picker shows no ${what}`);
}

/** The picker on screen, whatever it picks. */
export function openPicker(): HTMLElement | null {
  return screen.queryByRole("dialog");
}

function group(picker: HTMLElement, provider: string): HTMLElement {
  return within(picker).getByRole("group", { name: provider });
}

/** The row of `model` under `provider`, called by its first words alone. */
function rowOf(picker: HTMLElement, provider: string, model: string): HTMLElement {
  const rows = within(group(picker, provider)).getAllByRole("radio");
  return rows.find((row) => wordsOf(row.querySelector("b")) === model) ?? missing(model);
}

function searchOf(picker: HTMLElement): HTMLElement {
  return within(picker).getByRole("textbox");
}

/** Puts the keys on the list the way Tab enters it: on the picked row, or on the first one. */
function enterList(picker: HTMLElement) {
  const list = within(picker).getByRole("radiogroup", { name: "Model" });
  if (list.contains(document.activeElement) && document.activeElement?.role === "radio") return;
  const stops = [...list.querySelectorAll<HTMLElement>("[role=radio][tabindex='0']")];
  expect(stops, "Tab enters the list at one row").toHaveLength(1);
  stops[0]?.focus();
}

/** Takes `step` in the open picker, or reads there what it states. Enter in the search closes it. */
export async function runInPicker(user: UserEvent, step: PickerStep) {
  const picker = openPicker() ?? missing("dialog");
  switch (step.step) {
    case "pick_model": {
      const row = rowOf(picker, step.provider, step.model);
      expect(row.getAttribute("aria-disabled"), "the row can be picked").toBe("false");
      return user.click(row);
    }
    case "next_model":
    case "previous_model": {
      enterList(picker);
      await user.keyboard(step.step === "next_model" ? "{ArrowDown}" : "{ArrowUp}");
      const picked = within(picker).getByRole("radiogroup", { name: "Model" });
      const row = picked.querySelector("[aria-checked=true]");
      return expect(document.activeElement, "the focus follows the pick").toBe(row);
    }
    case "raise_effort":
    case "lower_effort":
      enterList(picker);
      return user.keyboard(step.step === "raise_effort" ? "{ArrowRight}" : "{ArrowLeft}");
    case "search_models": {
      const search = searchOf(picker);
      if (document.activeElement !== search) {
        enterList(picker);
        await user.keyboard("/");
        expect(document.activeElement, "/ goes to the search").toBe(search);
      }
      await user.clear(search);
      return step.text ? user.type(search, step.text, { skipClick: true }) : undefined;
    }
    case "enter_in_search":
      expect(document.activeElement).toBe(searchOf(picker));
      return user.keyboard("{Enter}");
    case "fold_older": {
      const folds = within(group(picker, step.provider)).getAllByRole("button", {
        name: /older version/,
      });
      return user.click(folds[0] ?? missing("older versions"));
    }
    case "take_effort": {
      const levels = within(picker).getByRole("radiogroup", { name: EFFORT });
      return user.click(within(levels).getByRole("radio", { name: step.level }));
    }
    case "take_own_effort": {
      await user.click(within(picker).getByRole("button", { name: /^Model default/ }));
      return expect(picker.contains(document.activeElement), "the focus stays inside").toBe(true);
    }
    case "look_for_models":
      return user.click(within(picker).getByRole("button", { name: LOOK_FOR_NEW_MODELS }));
    case "models_show": {
      const { step: _step, ...stated } = step;
      return expect(listOnScreen(picker)).toEqual(bare(stated));
    }
    case "picked_model_is":
      return expect(pickedOnScreen(picker)).toEqual([
        { provider: step.provider, model: step.model },
      ]);
    case "dock_shows": {
      const { step: _step, ...stated } = step;
      return expect(dockOnScreen(picker)).toEqual(bare(stated));
    }
    case "models_footer_says":
      return expect(footerOnScreen(picker)).toEqual({ scope: step.scope, checked: step.checked });
  }
}

/** The rows of the open picker, as a script states them. */
export function listOnScreen(picker: HTMLElement): ShownList {
  const list = within(picker).getByRole("radiogroup", { name: "Model" });
  return bare({
    sections: within(list).queryAllByRole("group").map(sectionOnScreen),
    no_match: wordsOf(list.querySelector(".picker-empty")),
  }) as ShownList;
}

function sectionOnScreen(section: HTMLElement): ShownSection {
  const told = (attribute: string) =>
    wordsOf(document.getElementById(section.getAttribute(attribute) ?? ""));
  const fold = section.querySelector("button[aria-expanded]");
  const rows = within(section).queryAllByRole("radio");
  const isOlder = (row: HTMLElement) =>
    fold !== null && (fold.compareDocumentPosition(row) & Node.DOCUMENT_POSITION_FOLLOWING) !== 0;
  return bare({
    provider: told("aria-labelledby"),
    status: told("aria-describedby"),
    rows: rows.filter((row) => !isOlder(row)).map(rowOnScreen),
    older: fold && { label: wordsOf(fold), rows: rows.filter(isOlder).map(rowOnScreen) },
    refused: wordsOf(section.querySelector(".model-refused")),
  }) as ShownSection;
}

function rowOnScreen(row: HTMLElement): ShownRow {
  const forbidden = wordsOf(row.querySelector("em"));
  expect(row.getAttribute("aria-disabled")).toBe(String(forbidden !== ""));
  return {
    label: wordsOf(row.querySelector("b")),
    tag: wordsOf(row.querySelector("small")),
    picked: row.getAttribute("aria-checked") === "true",
    forbidden,
  };
}

/** The provider and the label of each picked row on screen. */
function pickedOnScreen(picker: HTMLElement): { provider: string; model: string }[] {
  const { sections = [] } = listOnScreen(picker);
  return sections.flatMap(({ provider, rows = [], older }) =>
    [...rows, ...(older?.rows ?? [])]
      .filter((row) => row.picked)
      .map((row) => ({ provider, model: row.label })),
  );
}

/** What stands under the list. `aside` is what a place offers beside what the model is for. */
export function dockOnScreen(picker: HTMLElement, aside = ""): ShownDock {
  const dock = picker.querySelector<HTMLElement>(".model-dock") ?? missing("dock");
  const levels = within(dock).queryByRole("radiogroup", { name: EFFORT });
  const radios = levels ? within(levels).getAllByRole("radio") : [];
  const says = [...dock.querySelectorAll(".effort-head > :not(:first-child, button)")];
  const about = wordsOf(dock.querySelector("p"));
  return bare({
    about: aside && about.endsWith(aside) ? about.slice(0, -aside.length).trim() : about,
    levels: radios.map(wordsOf),
    level: wordsOf(radios.find((radio) => radio.getAttribute("aria-checked") === "true")),
    note: [...says, dock.querySelector(".effort-none")].map(wordsOf).filter(Boolean).join(" "),
    action: wordsOf(dock.querySelector(".effort-head > button")),
  }) as ShownDock;
}

/** The last line of the picker: its scope, and how old the lists are. */
function footerOnScreen(picker: HTMLElement): { scope: string; checked: string } {
  const [scope, checked] = picker.querySelector(".picker-foot")?.children ?? [];
  return { scope: wordsOf(scope), checked: wordsOf(checked) };
}
