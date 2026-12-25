// Runs the cases of a stopped run on the rendered way on, for the two suites that do: each person
// step as the clicks and keys a person makes, each daemon step as the answer to the request the
// screen sent, and each observation read from what the page shows.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { onScreenOf, settle } from "../../lib/onScreen";
import { ContinueWith, type NextPick } from "./ContinueWith";
import { CHOOSE_A_MODEL } from "./modelPicker";
import {
  answerCase,
  atTheMoment,
  openPicker,
  runInPicker,
  type ScriptedLists,
  wordsOf,
} from "./pickerOnScreen";
import {
  PICKER_SCRIPT,
  type PickerCase,
  type PickerStep,
  runSteps,
  type Step,
  type StoppedRunPlace,
} from "./pickerScript";

const { now, cases } = PICKER_SCRIPT;

class Driver {
  private readonly user = userEvent.setup({ delay: null });
  private readonly lists: ScriptedLists;
  private readonly sent: NextPick[] = [];

  constructor(place: StoppedRunPlace, scriptCase: PickerCase) {
    this.lists = answerCase(scriptCase, place);
    render(
      <QueryClientProvider client={new QueryClient()}>
        <ContinueWith stoppedOn={place.stopped_on} onContinue={(next) => this.sent.push(next)}>
          <button type="button">Retry</button>
        </ContinueWith>
      </QueryClientProvider>,
    );
  }

  private pill(): HTMLElement {
    // A sheet hides the page under it from a screen reader, and the pill with it.
    return screen.getByRole("button", {
      name: new RegExp(`^(Continue with |${CHOOSE_A_MODEL})`),
      hidden: true,
    });
  }

  async run(step: Step) {
    await this.take(step);
    await settle();
  }

  private async take(step: Step): Promise<unknown> {
    switch (step.step) {
      case "open_models":
        return this.user.click(this.pill());
      case "close_models":
        await this.user.keyboard("{Escape}");
        await settle();
        return expect(document.activeElement, "the focus goes back to the pill").toBe(this.pill());
      case "models_open":
        return expect(openPicker() !== null).toBe(step.open);
      case "models_listed":
      case "models_asked":
        return this.lists.take(step);
      case "goes_on_with": {
        const { model, provider } = step;
        expect(wordsOf(this.pill())).toBe(model ?? CHOOSE_A_MODEL);
        const spoken = this.pill().getAttribute("aria-label");
        return provider ? expect(spoken?.endsWith(`, ${provider}`)).toBe(true) : undefined;
      }
      case "pick_sent": {
        const go = screen.getByRole<HTMLButtonElement>("button", {
          name: "Continue",
          hidden: true,
        });
        // Without a model to name, going on as it was is what `Retry` does.
        if (step.pick == null) return expect(go.disabled).toBe(true);
        const done = screen.queryByRole("button", { name: "Done" });
        if (done) await this.user.click(done);
        await this.user.click(go);
        return expect(this.sent.pop()?.pick).toEqual(step.pick);
      }
      default:
        return runInPicker(this.user, step as PickerStep);
    }
  }

  nothingLeft() {
    this.lists.nothingLeft();
  }
}

/** Every case of a stopped run, on a screen `width` pixels wide. */
export function runStoppedRunsOn(width: number) {
  atTheMoment(now);

  describe(`the way on from a stopped run runs the script, ${width} pixels wide`, () => {
    it.each(
      cases.flatMap((scriptCase) =>
        "stopped_run" in scriptCase.place
          ? [[scriptCase.name, scriptCase, scriptCase.place.stopped_run] as const]
          : [],
      ),
    )("%s", async (_name, scriptCase, place) => {
      onScreenOf(width);
      const driver = new Driver(place, scriptCase);
      await settle();
      await runSteps(scriptCase.steps, (step) => driver.run(step));
      driver.nothingLeft();
    });
  });
}
