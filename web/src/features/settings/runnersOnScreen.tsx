// Runs the cases of the runners in Settings on the rendered table, for the two suites that do: each
// person step as the clicks and keys a person makes, each daemon step as the answer to the request
// the screen sent, and each observation read from what the page shows.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import { onScreenOf, settle } from "../../lib/onScreen";
import { type ConfigEdit, RUNNER_PERSONALITY_MAX_CHARS } from "../../protocol/generated";
import { CHOOSE_A_MODEL, LOOK_FOR_NEW_MODELS } from "../models/modelPicker";
import {
  answerCase,
  atTheMoment,
  dockOnScreen,
  openPicker,
  runInPicker,
  type ScriptedLists,
  wordsOf,
} from "../models/pickerOnScreen";
import {
  bare,
  editedRunners,
  formOf,
  PICKER_SCRIPT,
  type PickerCase,
  type PickerStep,
  runSteps,
  type SettingsPlace,
  type ShownFallback,
  type ShownRunner,
  type Step,
} from "../models/pickerScript";
import { ADD_RUNNER, ANOTHER_MODEL, FROM_OTHER_LAYERS } from "../models/runnerSettings";
import { Runners } from "./Runners";
import { useRunnerSettings } from "./useRunnerSettings";

const { now, cases } = PICKER_SCRIPT;

/** The runners over a draft that changes with each edit, as the page of a layer keeps them. */
function Layer({
  place,
  answers,
  onEdits,
}: {
  place: SettingsPlace;
  /** Whether the daemon answers each edit with the form of the draft. */
  answers: boolean;
  onEdits: (edits: ConfigEdit[]) => void;
}) {
  const [written, write] = useState<Record<string, unknown>>(place.runners ?? {});
  const [form, setForm] = useState(() => formOf(place, written));
  const runners = useRunnerSettings(place.project ?? null, form, (...edits) => {
    onEdits(edits);
    const after = editedRunners(written, edits);
    write(after);
    if (answers) setForm(formOf(place, after));
  });
  return (
    <>
      <Runners runners={runners} canEdit />
      <button
        type="button"
        disabled={!runners.settings.model.canSave()}
        onClick={() => runners.act({ kind: "create_runner" })}
      >
        Save
      </button>
    </>
  );
}

class Driver {
  private readonly user = userEvent.setup({ delay: null });
  private readonly lists: ScriptedLists;
  /** The edits no `edits_made` step took yet, oldest first. */
  private edits: ConfigEdit[] = [];

  constructor(place: SettingsPlace, scriptCase: PickerCase, answers: boolean) {
    this.lists = answerCase(scriptCase, place);
    render(
      <QueryClientProvider client={new QueryClient()}>
        <Layer place={place} answers={answers} onEdits={(edits) => this.edits.push(...edits)} />
      </QueryClientProvider>,
    );
  }

  /** The line of `name`, or of the runner being added. */
  private line(name?: string): HTMLElement {
    const line = lines().find((each) => {
      const field = each.querySelector("input");
      return name === undefined ? field !== null : wordsOf(each.querySelector("b")) === name;
    });
    if (!line) throw new Error(`the table has no ${name ?? "runner being added"}`);
    return line;
  }

  private picker(): HTMLElement {
    const picker = openPicker();
    if (!picker) throw new Error("nothing is open");
    return picker;
  }

  /** A sheet covers the page under it, which a person closes before they go on. */
  private async toThePage() {
    const done = screen.queryByRole("button", { name: "Done" });
    if (done) await this.user.click(done);
  }

  private async press(name: string) {
    await this.toThePage();
    return this.user.click(screen.getByRole("button", { name }));
  }

  private async inFallbacks(name: string | RegExp) {
    await this.user.click(within(this.picker()).getByRole("button", { name }));
    expect(this.picker().contains(document.activeElement), "the focus stays inside").toBe(true);
  }

  private async escape(control: () => HTMLElement) {
    await this.user.keyboard("{Escape}");
    await settle();
    expect(document.activeElement, "the focus goes back to its control").toBe(control());
  }

  async run(step: Step) {
    await this.take(step);
    await settle();
  }

  private async take(step: Step): Promise<unknown> {
    switch (step.step) {
      case "open_models": {
        await this.toThePage();
        const line = this.line(step.runner);
        const field = line.querySelector("input");
        // Enter in the name goes on to the model.
        if (field && document.activeElement === field) return this.user.keyboard("{Enter}");
        return this.user.click(controlOf(line, "rule"));
      }
      case "close_models": {
        const title = this.picker().getAttribute("aria-label") ?? "";
        const isNew = lines().every((line) => wordsOf(line.querySelector("b")) !== title);
        return this.escape(() => controlOf(this.line(isNew ? undefined : title), "rule"));
      }
      case "show_tab":
        return this.user.click(within(this.picker()).getByRole("tab", { name: step.tab }));
      case "follow_latest":
        return this.user.click(
          within(this.picker()).getByRole("button", { name: /^Follow the latest/ }),
        );
      case "open_fallbacks":
        await this.toThePage();
        return this.user.click(controlOf(this.line(step.runner), "fallbacks"));
      case "close_fallbacks": {
        const name = /^If (.*) can't run$/.exec(
          this.picker().getAttribute("aria-label") ?? "",
        )?.[1];
        return this.escape(() => controlOf(this.line(name), "fallbacks"));
      }
      case "add_fallback":
        return this.inFallbacks(new RegExp(`^${step.runner} `));
      case "move_fallback_up":
        return this.inFallbacks(`Move ${step.entry} up`);
      case "move_fallback_down":
        return this.inFallbacks(`Move ${step.entry} down`);
      case "remove_fallback":
        return this.inFallbacks(`Remove ${step.entry}`);
      case "another_model":
        return this.inFallbacks(ANOTHER_MODEL);
      case "remove_runner":
        await this.press(`Remove ${step.runner}`);
        return this.confirmRemoval();
      case "add_runner":
        await this.press(ADD_RUNNER);
        return expect(document.activeElement).toBe(this.line().querySelector("input"));
      case "name_runner": {
        const field = within(this.line()).getByRole("textbox", { name: "Runner name" });
        await this.user.clear(field);
        return step.name ? this.user.type(field, step.name) : undefined;
      }
      case "create_runner":
        return this.press("Save");
      case "cancel_runner":
        await this.press("Cancel");
        await settle();
        return expect(document.activeElement).toBe(
          screen.getByRole("button", { name: ADD_RUNNER }),
        );
      case "models_listed":
      case "models_asked":
        return this.lists.take(step);
      case "models_open":
        return expect(openPicker()?.querySelector("[role=radiogroup]") != null).toBe(step.open);
      case "lead_says":
        return expect(wordsOf(document.querySelector(".runners-lead"))).toBe(step.words);
      case "runners_show":
        return expect(lines().map(shownRunner)).toEqual(step.runners.map(bare));
      case "runner_shows": {
        const { step: _step, ...stated } = step;
        const shown = lines().map(shownRunner);
        return expect(shown.find(({ name }) => name === stated.name)).toEqual(bare(stated));
      }
      case "dock_shows": {
        const { step: _step, ...stated } = step;
        return expect(dockOnScreen(this.picker(), this.followLatest())).toEqual(bare(stated));
      }
      case "rule_shows": {
        const { step: _step, ...stated } = step;
        const picker = this.picker();
        const shown = {
          title: picker.getAttribute("aria-label"),
          tab: wordsOf(within(picker).getByRole("tab", { selected: true })),
          yaml: [...picker.querySelectorAll(".rule-yaml code")].map(wordsOf).join(" "),
          follow_latest: this.followLatest(),
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "checked_says": {
        const look = within(this.picker()).getByRole("button", { name: LOOK_FOR_NEW_MODELS });
        return expect(look.title).toBe(`${step.words}. ${LOOK_FOR_NEW_MODELS}.`);
      }
      case "fallbacks_show": {
        const { step: _step, ...stated } = step;
        const picker = this.picker();
        const others = within(picker).getByRole("group");
        const roles = within(others).getAllByRole("button");
        const shown = {
          title: picker.getAttribute("aria-label"),
          entries: within(picker).queryAllByRole("listitem").map(shownFallback),
          moves: within(picker).queryAllByRole("button", { name: /^Move .* up$/ }).length > 0,
          empty: wordsOf(picker.querySelector("ol + .picker-heading")),
          add: wordsOf(others.querySelector(".picker-heading")),
          others: roles.filter((row) => wordsOf(row) !== ANOTHER_MODEL).map(shownFallback),
          foot: wordsOf(picker.querySelector(".picker-foot")),
        };
        return expect(bare(shown)).toEqual(bare(stated));
      }
      case "can_save": {
        const save = screen.getByRole<HTMLButtonElement>("button", { name: "Save", hidden: true });
        return expect(!save.disabled).toBe(step.can);
      }
      case "edits_made": {
        const { edits } = this;
        this.edits = [];
        return expect(edits).toEqual(step.edits);
      }
      default:
        return runInPicker(this.user, step as PickerStep);
    }
  }

  /** A runner others fall back to says so before it goes, once the person could read it. */
  private async confirmRemoval() {
    const question = screen.queryByRole("dialog", { name: /^Remove/ });
    if (!question) return;
    const remove = within(question).getByRole<HTMLButtonElement>("button", { name: "Remove" });
    expect(wordsOf(question)).toMatch(/falls? back to it\./);
    await vi.waitFor(() => expect(remove.disabled).toBe(false));
    await this.user.click(remove);
  }

  private followLatest(): string {
    return wordsOf(this.picker().querySelector(".model-dock > p > .picker-link"));
  }

  finish() {
    this.lists.nothingLeft();
    expect(this.edits, "edits no step took").toEqual([]);
  }
}

function lines(): HTMLElement[] {
  // A sheet hides the page under it from a screen reader.
  return [...document.querySelectorAll<HTMLElement>(".runners-table > ul > li")];
}

function controlOf(line: HTMLElement, which: "rule" | "fallbacks"): HTMLElement {
  const control = line.querySelector<HTMLElement>(`.runner-${which} button`);
  if (!control) throw new Error(`the line has no ${which}`);
  return control;
}

function shownRunner(line: HTMLElement): ShownRunner {
  const field = line.querySelector("input");
  const name = field ? field.value : wordsOf(line.querySelector("b"));
  const control = controlOf(line, "rule");
  const label = wordsOf(control.querySelector("span"));
  const model = label === CHOOSE_A_MODEL ? "" : label;
  const said = control.getAttribute("aria-label") ?? "";
  const start = `Model for ${name || "the new runner"}: ${label}`;
  expect(said.startsWith(start), `${said} says ${start}`).toBe(true);
  const [provider = ""] = said.slice(start.length).replace(/^, /, "").split(".");
  const state = control.querySelector("small");
  const isNewer = state?.dataset.state === "newer_is_out";
  return bare({
    name,
    model,
    provider,
    today: isNewer ? "" : wordsOf(state),
    newer: isNewer ? wordsOf(state) : "",
    fallbacks: wordsOf(line.querySelector(".runner-fallbacks span")),
    inherited: wordsOf(line.querySelector(".runner-name small")) === FROM_OTHER_LAYERS,
    named_by: line.querySelector<HTMLElement>(".runner-remove")?.title,
    problem: wordsOf(line.querySelector(".runner-problem")),
  }) as ShownRunner;
}

function shownFallback(row: HTMLElement): ShownFallback {
  return bare({
    name: wordsOf(row.querySelector("b")),
    model: wordsOf(row.querySelector("small, b + span")),
    problem: wordsOf(row.querySelector("em")),
  }) as ShownFallback;
}

/** Every case of the runners, on a screen `width` pixels wide. */
export function runRunnersOn(width: number) {
  atTheMoment(now);
  it("keeps a runner's face and working style together when reopening and clearing them", async () => {
    onScreenOf(width);
    const place = { runners: { builder: { provider: "claude", model: "opus" } } };
    answerCase({ name: "identity", rule: "", place: { settings: place }, steps: [] }, {});
    const edits: ConfigEdit[] = [];
    render(
      <QueryClientProvider client={new QueryClient()}>
        <Layer place={place} answers onEdits={(changes) => edits.push(...changes)} />
      </QueryClientProvider>,
    );
    const user = userEvent.setup({ delay: null });
    const edit = screen.getByRole("button", { name: "Edit identity for builder" });
    await user.click(edit);
    const owl = screen.getByRole("radio", { name: "Owl" });
    await user.click(owl);
    await user.keyboard("{ArrowRight>}");
    await settle();
    await user.keyboard("{/ArrowRight}");
    expect(screen.getByRole("radio", { name: "Fox", checked: true })).toBe(document.activeElement);
    await user.type(
      screen.getByRole("textbox", { name: "Personality" }),
      "Check first.{Enter}Ask why.",
    );
    await user.click(screen.getByRole("button", { name: "Done" }));
    expect(editedRunners(place.runners, edits)).toEqual({
      builder: { ...place.runners.builder, icon: "fox", personality: "Check first.\nAsk why." },
    });
    await user.click(edit);
    expect(screen.getByRole("radio", { name: "Fox", checked: true })).toBe(document.activeElement);
    await user.click(screen.getByRole("button", { name: "Use default" }));
    await user.clear(screen.getByRole("textbox", { name: "Personality" }));
    await user.keyboard("{Escape}");
    expect(editedRunners(place.runners, edits).builder).toMatchObject({
      icon: "fox",
      personality: "Check first.\nAsk why.",
    });
    await user.click(edit);
    await user.click(screen.getByRole("button", { name: "Use default" }));
    const text = screen.getByRole("textbox", { name: "Personality" });
    await user.clear(text);
    await user.paste(`${"🦉".repeat(RUNNER_PERSONALITY_MAX_CHARS)}x`);
    expect(screen.getByRole("alert").textContent).toContain("Remove 1 character");
    const done = screen.getByRole("button", { name: "Done" });
    expect(done.hasAttribute("disabled")).toBe(true);
    await user.keyboard("{Backspace}");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(done.hasAttribute("disabled")).toBe(false);
    await user.clear(text);
    await user.click(done);
    expect(editedRunners(place.runners, edits)).toEqual(place.runners);
    expect(edit).toBe(document.activeElement);
  });

  const settings = cases.flatMap((scriptCase) =>
    "settings" in scriptCase.place
      ? [[scriptCase.name, scriptCase, scriptCase.place.settings] as const]
      : [],
  );

  describe.each([
    ["before the daemon answers an edit", false],
    ["with the form of each edit", true],
  ])(`the runners run the script, ${width} pixels wide, %s`, (_when, answers) => {
    it.each(settings)("%s", async (_name, scriptCase, place) => {
      onScreenOf(width);
      const driver = new Driver(place, scriptCase, answers);
      await settle();
      await runSteps(scriptCase.steps, (step) => driver.run(step));
      driver.finish();
    });
  });
}
