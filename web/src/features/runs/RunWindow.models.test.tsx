// @vitest-environment jsdom
// Runs the cases of a stopped run of the model picker's script on the box of a run's window: a run
// that stopped on the session of the case, whose daemon answers what the case says about models.
// Each step of a person is the clicks and keys they make, and what goes on is read from the request
// that their confirmation sends. `../models/models.script.test.ts` runs them on the bare model.
//
// Each case runs twice: on a wide screen, where the picker opens beside its pill, and on a phone,
// where it is a sheet over the box.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import { CHOOSE_A_MODEL } from "../models/modelPicker";
import {
  listsOf,
  openPicker,
  runInPicker,
  type ScriptedLists,
  wordsOf,
} from "../models/pickerOnScreen";
import {
  PICKER_SCRIPT,
  type PickerCase,
  type PickerStep,
  runSteps,
  type Step,
  type StoppedRunPlace,
  statusesOf,
} from "../models/pickerScript";
import {
  type Asked,
  Layout,
  offScreen,
  onScreen,
  passes,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "./runWindowApp";

const WAYS = [
  { name: "a wide screen", byHand: false },
  { name: "a phone", byHand: true },
];

const CASES = PICKER_SCRIPT.cases.flatMap((scriptCase) =>
  "stopped_run" in scriptCase.place
    ? [[scriptCase.name, scriptCase, scriptCase.place.stopped_run] as const]
    : [],
);

/** The daemon of a run that stopped on the session of a case. */
class StoppedDaemon extends RunDaemon {
  constructor(
    private readonly place: StoppedRunPlace,
    private readonly lists: ScriptedLists,
  ) {
    super("stopped");
    this.at.run.stopped_on = place.stopped_on;
  }

  protected override answerRead(asked: Asked): void {
    switch (asked.method) {
      case "provider.models":
        void Promise.resolve(this.lists.call(asked.params)).then(asked.answer);
        break;
      case "provider.status":
        asked.answer(statusesOf(this.place.stops));
        break;
      default:
        super.answerRead(asked);
    }
  }
}

class Driver {
  private readonly user = userEvent.setup({ delay: null });
  private readonly lists: ScriptedLists;
  private readonly daemon: StoppedDaemon;

  constructor(place: StoppedRunPlace, scriptCase: PickerCase) {
    this.lists = listsOf(scriptCase);
    this.daemon = new StoppedDaemon(place, this.lists);
    renderRunApp(this.daemon, RUN_ADDRESS);
  }

  /** The control that opens the picker, which a sheet hides from a screen reader. */
  private pill(): HTMLElement {
    const name = new RegExp(`^(Model: |${CHOOSE_A_MODEL}$)`);
    return screen.getByRole("button", { name, hidden: true });
  }

  private async click(element: Element | null | undefined) {
    if (!element) throw new Error("the page does not show it");
    await this.user.click(element);
    await settle();
  }

  async run(step: Step) {
    await this.take(step);
    await settle();
  }

  private async take(step: Step): Promise<unknown> {
    switch (step.step) {
      case "open_models":
        return this.click(this.pill());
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
      case "pick_sent":
        return expect(await this.goesOn()).toEqual(step.pick ?? null);
      default:
        return runInPicker(this.user, step as PickerStep);
    }
  }

  /**
   * Presses the button the pill belongs to, confirms, and gives the model of the request. The
   * daemon refuses it, so the run is still stopped after and the case goes on.
   */
  private async goesOn(): Promise<unknown> {
    const done = screen.queryByRole("button", { name: "Done" });
    if (done) await this.click(done);
    await this.click(this.pill().nextElementSibling);
    expect(openPicker(), "nothing of the picker shows while it confirms").toBeNull();
    await passes(CONFIRM_ARM_DELAY_MS);
    const confirmation = document.getElementById("run-confirmation");
    await this.click(confirmation?.querySelector("[data-main]"));
    const asked = this.daemon.next(({ method }) => method === "run.resume");
    asked.refuse({ code: "refused", problem: "Another run holds the project." });
    await settle();
    await this.click(
      within(confirmation as HTMLElement).getByRole("button", { name: "Back", hidden: true }),
    );
    return asked.params.model ?? null;
  }

  nothingLeft() {
    this.lists.nothingLeft();
  }
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));

afterEach(() => {
  cleanup();
  offScreen();
});

it("identifies the requested role when no assignment is recorded for a stopped session", async () => {
  onScreen();
  new Layout();
  const daemon = new RunDaemon("stopped");
  const stopped = daemon.at.run.stopped_on;
  if (!stopped) throw new Error("expected a stopped step");
  stopped.role = "reviewer";
  stopped.icon = "owl";
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  const pill = screen.getByRole("button", { name: /^Model: / });
  expect(pill.getAttribute("aria-description")).toBe("Workflow role: reviewer · owl");
});

it("names the requested role and its assignment when a reviewer retries", async () => {
  onScreen();
  new Layout();
  const daemon = new RunDaemon("stopped");
  const stopped = daemon.at.run.stopped_on;
  const step = daemon.at.run.route.nodes.find(({ path }) => path === stopped?.step);
  if (!stopped || !step) throw new Error("expected a stopped step");
  stopped.role = "reviewer";
  stopped.review_role = "review-2";
  step.seats = ["review-1", "review-2"].map((role) => ({
    role,
    agent_profile: "auditor",
    binding: { role: "reviewer", source: "machine" },
    model: "Opus 5.6",
    picked: false,
  }));
  renderRunApp(daemon, RUN_ADDRESS);
  await settle();
  const pill = screen.getByRole("button", { name: /^Model: / });
  expect(pill.getAttribute("aria-description")).toMatch(
    /review-2.*reviewer.*auditor.*server assignment/,
  );
  await userEvent.setup({ delay: null }).click(pill);
  await settle();
  const picker = screen.getByRole("dialog", { name: "Model" });
  expect(picker.textContent).toMatch(/review-2.*reviewer.*auditor.*server assignment/);
  expect(picker.textContent).not.toContain("review-1");
});

describe.each(WAYS)("a stopped run goes on by the script, on $name", ({ byHand }) => {
  it.each(CASES)("%s", async (_name, scriptCase, place) => {
    onScreen({ byHand });
    vi.setSystemTime(PICKER_SCRIPT.now);
    new Layout();
    const driver = new Driver(place, scriptCase);
    await settle();
    await runSteps(scriptCase.steps, (step) => driver.run(step));
    driver.nothingLeft();
  });
});
