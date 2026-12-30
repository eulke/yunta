// @vitest-environment jsdom
// Runs the script of a run's window on the rendered page: each step of a person as the clicks and
// keys they make, each step of the daemon as what it answers or pushes to the page, and each
// observation read from what the page shows. `runWindow.test.ts` runs it on the bare model.
//
// Each case runs twice: on a wide screen by pointer, and on a phone by hand, where the evidence and
// the side chat cover the window and no text takes the focus that a person did not ask to write in.
//
// What a page does that the model alone does not, and how a step reads here:
// - The row of an agent at work opens by itself, so its session is read with no step for it. A step
//   that opens a row closes it first, and only the sessions a step opened count as reads.
// - A decision and the next run are alone in the box, whose own words say whom they are for. The
//   page repeats it for an agent only, or where there are several to choose from.
// - What is tapped to raise a limit stays out of the text beside it, so the amount is read from
//   where it is. That text asks for another amount, where the model has an example of one.
// - A length is read from a bar, which draws hundredths of one per cent.
// - An answer the daemon gives late reaches a page as the run it pushes: no thread comes unasked.
//
// Reached by: `crates/testkit/data/run_window_script.json`, `crates/protocol/src/thread.rs`,
// `crates/protocol/src/side_chat.rs`.

import { onlineManager } from "@tanstack/react-query";
import { act, cleanup, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { resetsAt } from "../../components/QuotaWindows";
import { partKey } from "../../lib/format";
import { markOf } from "../../lib/marks";
import type { ErrorCode, MeterLevel, Part, ProtocolError } from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { openPicker, runInPicker } from "../models/pickerOnScreen";
import type { Along } from "../models/relay";
import { liveRunsOf } from "./liveRuns";
import {
  ANSWER,
  OPEN_USAGE,
  RAISE_THE_LIMIT,
  READ_AGAIN,
  READING_OPTIONS,
  RESUME_FROM_CHECKPOINT,
  SEND_AGAIN,
  TAKE_BACK,
  UNCHECKED_INPUTS,
} from "./runWindow";
import {
  type Asked,
  Layout,
  offScreen,
  onScreen,
  passes,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  type Sight,
  settle,
} from "./runWindowApp";
import {
  decisionAt,
  momentCalled,
  readWithWords,
  SCRIPT,
  type ScriptCase,
  type ScriptPlace,
  type ShownBox,
  type ShownCall,
  type ShownChatCost,
  type ShownChatRow,
  type ShownConfirmation,
  type ShownLimit,
  type ShownMeter,
  type ShownNewLimit,
  type ShownNote,
  type ShownPlanFit,
  type ShownQuestion,
  type ShownSaid,
  type ShownUsageCard,
  type ShownWaiting,
  type Step,
} from "./runWindowScript";

const WAYS = [
  { name: "a wide screen, by pointer", byHand: false },
  { name: "a phone, by hand", byHand: true },
];

/** The longest a step waits second by second: every other one is a few seconds. */
const AWAKE_MS = 60_000;

type StepOf<K extends Step["step"]> = Extract<Step, { step: K }>;

/** What an element says, as one line. */
function words(element: Element | null | undefined): string {
  return (element?.textContent ?? "").replace(/\s+/g, " ").trim();
}

/** What an element says to who sees it, its lines as they are. */
function text(element: Element | null | undefined): string {
  return (element?.textContent ?? "").trim();
}

/** Text `user.type` types as written: `{` and `[` open key names unless doubled. */
function typed(written: string): string {
  return written
    .replaceAll("{", "{{")
    .replaceAll("[", "[[")
    .replaceAll("\n", "{Shift>}{Enter}{/Shift}");
}

function all<T extends HTMLElement = HTMLElement>(
  selector: string,
  within_: ParentNode = document,
): T[] {
  return [...within_.querySelectorAll<T>(selector)];
}

function one<T extends HTMLElement = HTMLElement>(
  selector: string,
  within_: ParentNode = document,
): T {
  const [first] = all<T>(selector, within_);
  if (!first) throw new Error(`the page has no \`${selector}\``);
  return first;
}

/** What a button is called: its words without whom it goes to or why it is off. */
function labelOf(button: HTMLElement): string {
  const named_ = button.getAttribute("aria-label");
  if (named_) return named_.replace(/^Send to .+$/, "Send");
  const copy = button.cloneNode(true) as HTMLElement;
  for (const aside of all("small, [hidden], .run-recommended", copy)) aside.remove();
  return words(copy);
}

/** What a button and a note say when a step leaves it out. */
const BUTTON = { to: null, main: false, recommended: false, model: null, off: null };
const NOTE = { says: "", editable: true };
const WAY = { picked: false, blocked: null };
const PILL = ".run-goes-on > .pill";

function shownButton(button: HTMLElement) {
  const why = button.querySelector("[hidden]");
  expect(button.getAttribute("aria-disabled")).toBe(String(why !== null));
  return {
    label: labelOf(button),
    to: words(button.querySelector("small > span:last-child")) || null,
    main: button.dataset.main === "true",
    recommended: button.querySelector(".run-recommended") !== null,
    model: button.previousElementSibling?.matches(PILL)
      ? words(button.previousElementSibling)
      : null,
    off: why && words(why),
  };
}

/** The sign beside the heading of the box. With no heading nothing is asked. */
function signOf(box: HTMLElement): string {
  const sign = box.querySelector<SVGElement>(".run-asked > svg");
  return sign?.dataset.mark ?? markOf("Asks", "nothing");
}

function shownWay(way: HTMLElement) {
  const input = one<HTMLInputElement>("input", way);
  const why = way.querySelector(".way-why");
  expect(input.getAttribute("aria-disabled")).toBe(String(why !== null));
  return {
    name: words(one("b", way)),
    says: words(one("small:not(.way-why)", way)),
    picked: input.checked,
    blocked: why && words(why),
  };
}

/** What there is of each when a step leaves it out, and when the page has none of it. */
const NEW_LIMIT = { line: "", amount: "", was: null };
const PLAN_FIT = { title: "", line: "", amount: "", expected: 0 };
const CHAT_COST = { answered_by: "", amount: "", level: "clear" };

function levelOf(shown: ParentNode | null): MeterLevel {
  const sign = shown?.querySelector<SVGElement>(".usage-mark[data-level]");
  return (sign?.dataset.level as MeterLevel | undefined) ?? "clear";
}

function shownMeter(meter: HTMLElement, reader: string): Required<ShownMeter> {
  const [amount, aside] = all(".usage-amount", meter).map(words);
  return {
    amount: amount ?? "",
    level: levelOf(meter),
    aside: aside ?? "",
    left: words(meter.querySelector(".usage-left")),
    reader,
  };
}

/**
 * How long a part of `bar` is, or where a mark on it stands, in the unit its limit counts: `stated`
 * when it is within what a screen draws of that.
 */
function lengthOn(bar: HTMLElement, part: string, stated: number): number | null {
  const at = (name: string) => {
    const style = bar.querySelector<HTMLElement>(`[data-part=${name}]`)?.style;
    return style && Number.parseFloat(style.left || style.flexBasis) / 100;
  };
  const length = at(part);
  if (length === undefined) return null;
  const scale = Number(bar.getAttribute("aria-valuemax")) / (at("limit") ?? 1);
  return Math.abs(length * scale - stated) <= scale / 1_000 ? stated : length * scale;
}

function shownNewLimit(where: HTMLElement, stated: ShownNewLimit | undefined) {
  const granted = where.querySelector<HTMLElement>(".run-granted");
  const line = words(granted?.querySelector(".run-line"));
  if (!line) return NEW_LIMIT;
  const bar = granted?.querySelector<HTMLElement>("[role=meter]");
  return {
    line,
    // The bar says to who hears it more than the amount.
    amount: bar ? startOf(bar.getAttribute("aria-valuetext"), stated?.amount) : "",
    was: bar ? lengthOn(bar, "was", stated?.was ?? 0) : null,
  };
}

/** `says`, or what a step states of it when that is how it starts. */
function startOf(says: string | null, stated: string | undefined): string {
  return stated && says?.startsWith(stated) ? stated : (says ?? "");
}

function shownPlanFit(box: HTMLElement, stated: ShownPlanFit | undefined) {
  const fit = box.querySelector<HTMLElement>(".run-fits");
  if (!fit) return PLAN_FIT;
  const bar = one("[role=meter]", fit);
  return {
    title: words(one("h3", fit)),
    line: words(one(".run-line", fit)),
    amount: startOf(bar.getAttribute("aria-valuetext"), stated?.amount),
    expected: lengthOn(bar, "expected", stated?.expected ?? 0),
  };
}

function shownAmount(where: HTMLElement) {
  const field = where.querySelector<HTMLInputElement>(".run-amount input[type=text]");
  const taps = all<HTMLInputElement>(".run-amount input[type=radio]", where);
  const chosen = words(taps.find(({ checked }) => checked)?.parentElement);
  return {
    amount: field?.value || chosen,
    amounts: taps.map((tap) => words(tap.parentElement)),
    chosen,
    placeholder: field?.placeholder ?? "",
  };
}

function shownLimit(form: HTMLElement, stated: ShownLimit | undefined) {
  const [cap, ...nodes] = all<HTMLSelectElement>(".run-limit select", form);
  if (!cap) return null;
  const { placeholder, ...amount } = shownAmount(form);
  return {
    cap: cap.value,
    ...(stated?.caps && { caps: [...cap.options].map(words) }),
    ...amount,
    placeholder: placeholder === "Another amount" ? stated?.placeholder : placeholder,
    new_limit: shownNewLimit(form, stated?.new_limit),
    nodes: nodes.flatMap(({ options }) => [...options].map(({ value }) => value).filter(Boolean)),
  };
}

function shownUsageCard(card: HTMLElement): Record<keyof Omit<ShownUsageCard, "meter">, unknown> {
  return {
    parts: all(".usage-card-parts > li", card).map(words),
    models: all(".usage-card-rows > li", card).map((row) => {
      const provider = words(one("b", row));
      const about = words(one("span:has(> b)", row)).slice(provider.length).trim();
      const [model, ...in_progress] = about.split(", ");
      return {
        provider,
        model,
        used: words(one("strong", row)),
        in_progress: in_progress.join(", "),
      };
    }),
    plans: all(".usage-card-plans > li", card).map((row) => ({
      provider: row.title,
      name: words(one(":scope > span:not(.usage-bar)", row)),
      used: words(one("strong", row)),
      level: levelOf(row),
      resets_at: words(row.querySelector("small")),
    })),
    who_pays: words(card.querySelector(".usage-card-foot > p")),
    raises_the_limit: all("button", card).some((button) => words(button) === RAISE_THE_LIMIT),
  };
}

function shownNote(note: HTMLElement): Required<ShownNote> {
  return {
    place: words(one("small", note)),
    words: text(one("p:not(.run-line)", note)),
    says: words(note.querySelector(".run-line")),
    editable: all("button", note).some((button) => labelOf(button).startsWith("Remove")),
  };
}

function shownWaiting(row: HTMLElement): Required<ShownWaiting> {
  return {
    question: words(one("strong", row)),
    detail: text(row.querySelector("small:not([data-tone])")),
    caution: words(row.querySelector("small[data-tone=caution]")),
    answerable: all("button", row).some((button) => labelOf(button) === ANSWER),
  };
}

function shownInputs(where: HTMLElement): Record<string, string> {
  const inputs = where.querySelector(`section[aria-label="${UNCHECKED_INPUTS}"]`);
  const rows = inputs ? all("dl > div", inputs) : [];
  return Object.fromEntries(
    rows.map((row) => [text(one("dt", row)), one("dd", row).textContent ?? ""]),
  );
}

function shownQuestion(question: HTMLElement): ShownQuestion {
  const field = question.querySelector<HTMLInputElement>("input[type=text]");
  const chosen = question.querySelector("input:checked");
  return {
    text: words(one("legend, label[for]", question)),
    answer: field ? field.value : words(chosen?.parentElement),
    says: words(one("small", question)),
  };
}

/** What an agent is at while it works. */
const LIVE_LINE = ".run-said > .run-tool-line";

/** An answer without the name of who wrote it, and that name. */
function signedBy(prose: HTMLElement): { said: string; by: string } {
  const copy = prose.cloneNode(true) as HTMLElement;
  const name = copy.querySelector(".run-by");
  name?.remove();
  return { said: text(copy), by: words(name) };
}

const CALL_WORDS = ["running", "failed", "incomplete"];

function shownCall(call: HTMLElement): ShownCall {
  const said = words(one(".run-time", call)).split(" · ");
  const took = said.filter((it) => it && !CALL_WORDS.includes(it)).join(" · ");
  const status = words(one(".run-mark", call));
  return {
    about: words(call.querySelector(".run-call-about > code")),
    status,
    ...(took ? { took } : {}),
  };
}

function questionOf(exchange: HTMLElement): string {
  const about = words(exchange.querySelector(".run-asks > small"));
  return words(one(".run-asks", exchange)).slice(about.length).trim();
}

const OFFERS = ["Stop", "Ask again", "Copy"];

/** The way to use an answer, whose words say what it does here. */
function draftOf(exchange: HTMLElement): HTMLElement | undefined {
  return all("button", one(".run-chat-acts", exchange)).find((it) => !OFFERS.includes(words(it)));
}

function shownExchange(exchange: HTMLElement): ShownChatRow {
  const buttons = all("button", one(".run-chat-acts", exchange)).map(words);
  const offers = OFFERS.filter((offer) => buttons.includes(offer));
  const said = {
    about: words(exchange.querySelector(".run-asks > small")),
    reading: words(exchange.querySelector(".run-reading")),
    by: words(exchange.querySelector(".run-answered-by")),
    draft: words(draftOf(exchange)),
    used: words(exchange.querySelector(".run-used")),
    problem: words(exchange.querySelector(".run-line")),
  };
  return {
    kind: "exchange",
    question: questionOf(exchange),
    answer: text(exchange.querySelector(".run-prose")),
    ...Object.fromEntries(Object.entries(said).filter(([, it]) => it)),
    offers,
  } as ShownChatRow;
}

function shownChatCost(line: HTMLElement): Required<ShownChatCost> {
  return {
    answered_by: words(one(".run-cost-says > span", line)),
    amount: words(line.querySelector(".usage-amounts")),
    level: levelOf(line),
  };
}

function withAnswer(row: ShownChatRow): ShownChatRow {
  return row.kind === "moment" ? row : { answer: "", ...row };
}

/** What the script calls the decision with this id. */
function decisionOf(id: string) {
  const held = Object.values(SCRIPT.decisions).find((decision) => decision.id === id);
  return found(held, id);
}

function found<T>(held: T | undefined | null, name: string): T {
  if (held === undefined || held === null) throw new Error(`the page does not show \`${name}\``);
  return held;
}

function refusal(code: ErrorCode, problem: string): ProtocolError {
  return { code, problem };
}

/** Every field a step states. One it leaves out may read anything. */
function states(
  { step: _, ...stated }: { step: Step["step"] },
  seen: Readonly<Record<string, unknown>>,
) {
  const same = Object.keys(stated).map((name) => [name, seen[name]]);
  expect(withoutMarks(Object.fromEntries(same))).toEqual(withoutMarks(stated));
}

/** What the eye reads of text with `code` in it: the window paints the code and not its marks. */
function withoutMarks(said: unknown): unknown {
  if (typeof said === "string") return said.replace(/`([^`\n]+)`/g, "$1");
  if (Array.isArray(said)) return said.map(withoutMarks);
  if (said === null || typeof said !== "object") return said;
  return Object.fromEntries(
    Object.entries(said).map(([name, value]) => [name, withoutMarks(value)]),
  );
}

class Driver {
  readonly user = userEvent.setup({ delay: null });
  readonly daemon: RunDaemon;
  private readonly app: ReturnType<typeof renderRunApp>;
  private startKey: string | null = null;

  constructor(
    { at, role }: ScriptCase,
    readonly byHand: boolean,
    private readonly sight: Sight,
  ) {
    this.daemon = new RunDaemon(at, role);
    this.app = renderRunApp(this.daemon);
  }

  private get place(): string {
    return this.app.router.state.location.pathname;
  }

  private async click(element: HTMLElement) {
    await this.user.click(element);
    await settle();
  }

  private async write(into: HTMLElement, written: string) {
    const field = into as HTMLTextAreaElement;
    // A person writes at the end of what is there, and a step says the whole text.
    await this.user.click(field);
    await this.user.clear(field);
    if (written) await this.user.type(field, typed(written), { skipClick: true });
    await settle();
  }

  private async goTo(address: string, search: Record<string, string> = {}) {
    const { router } = this.app;
    await act(async () => {
      await router.navigate({ to: address as never, search: search as never });
    });
    await settle();
  }

  // What is on the page.

  private box(): HTMLElement {
    return screen.getByRole("region", { name: "Write to the run", hidden: true });
  }

  private get text(): HTMLTextAreaElement {
    return one<HTMLTextAreaElement>("#run-message");
  }

  private button(label: string, where: HTMLElement): HTMLElement {
    const buttons = within(where).queryAllByRole("button", { hidden: true });
    return found(
      buttons.find((button) => labelOf(button) === label),
      label,
    );
  }

  /** Presses the words that open the ways the run can go, unless they are as `open` already. */
  private async showLeeway(open: boolean) {
    const opens = one(".run-leeway > [role=button]", this.box());
    if (opens.getAttribute("aria-expanded") !== String(open)) await this.click(opens);
    expect(opens.getAttribute("aria-expanded")).toBe(String(open));
  }

  private card(): HTMLElement {
    const card = openPicker();
    expect(card?.querySelector("#run-usage-card"), "the card of the usage").toBeTruthy();
    return found(card, "the card of the usage");
  }

  private confirmation(): HTMLElement {
    return one("#run-confirmation");
  }

  private chat(): HTMLElement {
    return screen.getByRole("complementary", { name: "Side chat" });
  }

  private exchange(question: string, offers: string): HTMLElement {
    const exchanges = all(".run-exchange", this.chat());
    const at = exchanges.find(
      (exchange) =>
        questionOf(exchange) === question &&
        all("button", exchange).some((button) => words(button) === offers),
    );
    return this.button(offers, found(at, question));
  }

  /** A button of the note with these words, since a place can have several. */
  private note(step: { place: string; words: string }, act_: "Open" | "Remove"): HTMLElement {
    const row = all(".run-note", this.box()).find((note) => {
      const shown = shownNote(note);
      return shown.place === step.place && shown.words === step.words;
    });
    return within(found(row, `${step.place}: ${step.words}`)).getByRole("button", {
      name: `${act_} the note on ${step.place}`,
    });
  }

  private outgoing(written: string): HTMLElement {
    return found(
      all(".run-thread > .run-entry:not([id])").find(
        (entry) => text(one(".run-bubble", entry)) === written,
      ),
      written,
    );
  }

  /** The entry of the step `session` works for, with the sessions its row shows in order. */
  private stepOf(session: string): { entry: string; sessions: readonly string[] } {
    const steps = this.daemon.at.thread.entries.flatMap(({ id, body }) =>
      body.kind === "step" && body.sessions.includes(session)
        ? [{ entry: id, sessions: body.sessions }]
        : [],
    );
    return found(steps[0], session);
  }

  private row(session: string): HTMLElement {
    const { entry } = this.stepOf(session);
    return one(".run-step", found(document.getElementById(`entry-${entry}`), session));
  }

  /** What the row shows of `session` alone. A closed one is all there is of it. */
  private talk(session: string): HTMLElement {
    const row = this.row(session);
    if (!this.isOpen(row)) return row;
    const at = this.stepOf(session).sessions.indexOf(session);
    return found(all(".run-talk", row)[at], session);
  }

  private isOpen(row: HTMLElement): boolean {
    return one("button", row).getAttribute("aria-expanded") === "true";
  }

  // What the person does.

  /** Opens the evidence of `part`, or what the thread shows of it. */
  private async open({ part, passage, removed }: ScriptPlace) {
    switch (part.kind) {
      case "step":
        await this.uncover();
        await this.click(one("button", this.inTheThread(part)));
        return;
      case "choice":
        // It is read where it stands: having it in front of them is all a person does.
        await this.uncover();
        await this.sight.comes(found(this.inTheThread(part).closest(".plan-block"), "the choices"));
        await settle();
        return;
      case "changed_file":
        await this.goTo(this.place, {
          place: `file:${part.path}`,
          ...(passage ? { lines: `${passage.start}` } : {}),
          ...(removed ? { in: "base" } : {}),
        });
        return;
      default:
        throw new Error(`the driver opens no ${part.kind}`);
    }
  }

  /** On a phone what covers the thread closes before a person reaches it. */
  private async uncover() {
    if (!this.byHand) return;
    for (const name of ["Close", "Go to run"]) {
      const close = all(":is(.run-side, .run-chat) > header > button").find((button) =>
        words(button).includes(name),
      );
      if (close) await this.click(close);
    }
  }

  private inTheThread(part: Extract<Part, { kind: "step" | "choice" }>): HTMLElement {
    return one(`.plan-card [data-place="${partKey(part)}"]`);
  }

  /** What can be done with the place that is open: `Quote in note`, `Ask about this`. */
  private acts(place: ScriptPlace): HTMLElement[] {
    if (place.part.kind === "choice")
      return all("button", one(".plan-acts", this.inTheThread(place.part)));
    const rows = all(".run-acts", one(".run-side"));
    // Under the chosen lines there are some of their own.
    return all("button", found(place.passage ? rows.at(-1) : rows[0], "what can be done"));
  }

  async take(step: Step) {
    if (step.step !== "chat_is") {
      await act(async () => this.daemon.chatIsRead());
      await settle();
    }
    switch (step.step) {
      case "began_with":
        // The person who started it is the one the daemon of the test knows.
        liveRunsOf(this.app.queries, "ana").began(this.daemon.at.run.id, step.warnings);
        return;
      case "open":
        if (this.place === RUN_ADDRESS) {
          // The person comes back to a page that was there all along.
          await act(async () => {
            window.dispatchEvent(new Event("visibilitychange"));
          });
          return settle();
        }
        return this.click(screen.getByRole("link", { name: "Open the run" }));
      case "leave":
        return this.click(screen.getByRole("link", { name: "Go elsewhere" }));
      case "go_to": {
        const { question } = decisionOf(step.decision);
        const waiting = all(".run-waiting").find((row) => words(row).includes(question));
        return this.click(this.button(ANSWER, found(waiting, question)));
      }
      case "write_to": {
        await this.click(within(this.box()).getByRole("button", { name: /^Recipient:/ }));
        return this.click(screen.getByRole("menuitemradio", { name: step.to }));
      }
      case "write":
        return this.write(this.text, step.text);
      case "quote": {
        await this.open(step);
        const quotes = this.acts(step).find((act_) => labelOf(act_).startsWith("Quote in "));
        // Where nothing can be quoted there is nothing to press.
        return quotes && this.click(quotes);
      }
      case "ask_about": {
        await this.open(step);
        const asks = this.acts(step).find((act_) => labelOf(act_) === "Ask about this");
        return this.click(found(asks, "Ask about this"));
      }
      case "quote_offers": {
        await this.open(step);
        const offers = this.acts(step).map(labelOf);
        expect(offers.filter((says) => says.startsWith("Quote"))).toEqual(
          step.says ? [step.says] : [],
        );
        return;
      }
      case "drop_quote":
        return this.click(this.button("Remove quote", this.box()));
      case "keep_note":
        return this.click(this.button("Keep note", this.box()));
      case "open_note":
        return this.click(this.note(step, "Open"));
      case "remove_note":
        return this.click(this.note(step, "Remove"));
      case "answer_question":
        return this.answers(step);
      case "set_amount": {
        // At once, as a step says it: each key would be an amount of its own.
        const field = one<HTMLInputElement>(".run-amount input[type=text]", this.box());
        await this.user.tripleClick(field);
        field.select();
        if (step.amount) await this.user.paste(step.amount);
        else await this.user.keyboard("{Backspace}");
        return settle();
      }
      case "show_leeway":
        return this.showLeeway(step.open);
      case "pick_leeway": {
        await this.showLeeway(true);
        const way = all(".run-ways .way", this.box()).find(
          (row) => shownWay(row).name === step.option,
        );
        await this.click(one("label", found(way, step.option)));
        // A pick closes them, and the script looks at them still.
        return this.showLeeway(true);
      }
      case "tap_amount": {
        const amounts = all(".run-amount .run-values > label", this.box());
        const tapped = amounts.find((amount) => words(amount) === step.amount);
        return this.click(one("input", found(tapped, step.amount)));
      }
      case "open_usage":
        await this.click(one(".run-meter"));
        expect(document.activeElement?.id, "the focus goes into the card").toBe("run-usage-card");
        return;
      case "close_usage":
        await this.user.keyboard("{Escape}");
        await settle();
        expect(document.activeElement, "the focus goes back to the meter").toBe(one(".run-meter"));
        return;
      case "raise_the_limit":
        return this.click(this.button(RAISE_THE_LIMIT, this.card()));
      case "open_usage_in_the_record":
        return this.click(this.button(OPEN_USAGE, this.card()));
      case "press": {
        // A sheet covers the box, and its own button closes it.
        const done = this.byHand && screen.queryByRole("button", { name: "Done" });
        if (done) await this.click(done);
        if (step.button === "Interrupt turn…") {
          await this.click(within(this.box()).getByRole("button", { name: /^Recipient:/ }));
          return this.click(screen.getByRole("menuitem", { name: step.button }));
        }
        return this.click(this.button(step.button, one(".run-bar", this.box())));
      }
      case "open_models":
        return this.click(one(PILL));
      case "pick_model":
        await runInPicker(this.user, step);
        return settle();
      case "close_models":
        await this.user.keyboard("{Escape}");
        await settle();
        expect(document.activeElement, "the focus goes back to the pill").toBe(one(PILL));
        return;
      case "pick": {
        const items = await this.menu();
        return this.click(
          found(
            items.find((item) => words(item) === step.item),
            step.item,
          ),
        );
      }
      case "resume_from_checkpoint":
        return this.click(this.button(RESUME_FROM_CHECKPOINT, one(".run-head")));
      case "set_limit": {
        const cap = screen.getByRole("combobox", { name: "Limit" });
        const asked = this.daemon.sent.length;
        await this.user.selectOptions(cap, step.cap);
        await settle();
        // A limit of the whole run offers no step to choose.
        const node = screen.queryByRole("combobox", { name: "For" });
        if (!node) return;
        // The limit is picked before its step, and what is asked in between is of neither.
        if (step.node) this.daemon.forget(asked);
        await this.user.selectOptions(node, step.node ?? "");
        return settle();
      }
      case "accept": {
        if (!document.getElementById("run-confirmation")) {
          // Nothing is accepted where nothing is asked.
          expect([step.on, screen.queryAllByRole("checkbox")]).toEqual([false, []]);
          return;
        }
        const accept = within(this.confirmation()).getByRole<HTMLInputElement>("checkbox");
        if (accept.checked !== step.on) await this.click(accept);
        expect(accept.checked).toBe(step.on);
        return;
      }
      case "confirm": {
        const main = one(".run-bar [data-main]", this.confirmation());
        // A confirmation the run left behind has nothing to press but the way to read it again.
        return labelOf(main) === READ_AGAIN ? undefined : this.click(main);
      }
      case "back":
        return this.click(this.button("Back", this.confirmation()));
      case "read_again": {
        const isSending = this.button("Back", this.confirmation()).ariaDisabled === "true";
        // One on its way cannot be read again, and what the case states next says nothing changed.
        if (isSending) return;
        return this.click(this.button(READ_AGAIN, this.confirmation()));
      }
      case "send_again":
        return this.click(this.button(SEND_AGAIN, this.outgoing(step.text)));
      case "take_back":
        return this.click(this.button(TAKE_BACK, this.outgoing(step.text)));
      case "open_place":
        return this.open({ part: step.part, words: "" });
      case "open_row": {
        await this.uncover();
        const row = this.row(step.session);
        if (this.isOpen(row)) await this.click(one("button", row));
        this.daemon.counts(step.session);
        return this.click(one("button", this.row(step.session)));
      }
      case "close_row": {
        const row = this.row(step.session);
        expect(this.isOpen(row)).toBe(true);
        return this.click(one("button", row));
      }
      case "read_further_back":
        return this.click(this.button("Show what it said before", this.row(step.session)));
      case "open_chat":
        return this.click(this.button("Side chat", one(".run-head")));
      case "close_chat":
        return this.click(one("header > button", this.chat()));
      case "write_in_chat":
        return this.write(one("#run-question"), step.text);
      case "ask":
        if (this.byHand)
          return this.click(within(this.chat()).getByRole("button", { name: "Ask" }));
        await this.user.click(one("#run-question"));
        await this.user.keyboard("{Enter}");
        return settle();
      case "suggest":
        return this.click(this.button(step.question, one(".run-suggestions")));
      case "stop_chat":
        return this.click(this.button("Stop", this.chat()));
      case "ask_again":
        return this.click(this.exchange(step.question, "Ask again"));
      case "use_draft": {
        const exchange = all(".run-exchange", this.chat()).find(
          (one_) => questionOf(one_) === step.question,
        );
        const use = draftOf(found(exchange, step.question));
        return this.click(found(use, "the draft"));
      }
      case "wait": {
        // Hours go by at once, as on a machine that sleeps: the clock of the page paints each second.
        const asleep = Math.max(0, step.ms - AWAKE_MS);
        vi.setSystemTime(Date.now() + asleep);
        return passes(step.ms - asleep);
      }
      default:
        return this.itsDaemon(step);
    }
  }

  private async answers({ question, answer = null }: StepOf<"answer_question">) {
    const [asked] = this.daemon.at.decisions.flatMap(({ questions }) =>
      (questions?.questions ?? []).filter(({ id }) => id === question),
    );
    const row = found(
      all(".run-question").find((shown) => words(shown).startsWith(found(asked, question).text)),
      question,
    );
    const field = row.querySelector<HTMLInputElement>("input[type=text]");
    if (field) return this.write(field, answer ?? "");
    const label = answer === "true" ? "Yes" : answer === "false" ? "No" : answer;
    const radio = within(row)
      .getAllByRole<HTMLInputElement>("radio")
      .find((value) => (label === null ? value.checked : words(value.parentElement) === label));
    return this.click(found(radio, String(answer)));
  }

  /** Opens the menu of the run and gives its items. */
  private async menu(): Promise<HTMLElement[]> {
    if (!screen.queryByRole("menu")) {
      await this.click(this.button("More actions", one(".run-head")));
    }
    return within(screen.getByRole("menu")).getAllByRole("menuitem");
  }

  /** What the daemon answers or says by itself. */
  private async itsDaemon(step: Step) {
    const { daemon } = this;
    const says = async (say: () => void) => {
      await act(async () => say());
      return settle();
    };
    const next = (...methods: string[]) => daemon.next(({ method }) => methods.includes(method));
    switch (step.step) {
      case "run_moves":
        return says(() => daemon.moves(step.to));
      case "late_answer":
        return says(() => daemon.says(momentCalled(step.of)));
      case "hold_reads":
        daemon.holds = true;
        return;
      case "answer_reads":
        return says(() => daemon.answerReads(step.as_at));
      case "fail_reads":
        return says(() => daemon.failReads(step.fix));
      case "link":
        return this.link(step);
      case "words_would_go": {
        const asked = next("decision.get");
        const view = readWithWords(daemon.at, asked.params.decision_id, step);
        return says(() => asked.answer(view));
      }
      case "grant_would_do": {
        const preview = found(SCRIPT.previews[step.preview], step.preview);
        return says(() => next("run.grant_preview").answer(preview));
      }
      case "accept_message":
        return says(() => next("session.steer").answer({ status: "accepted" }));
      case "note_kept": {
        const asked = next("decision.note");
        daemon.at = momentCalled(step.to);
        return says(() => asked.answer(decisionAt(daemon.at, asked.params.decision_id)));
      }
      case "refuse": {
        const asked = daemon.next(({ method }) => !method.startsWith("side_chat."));
        return says(() => asked.refuse(refusal(step.code, step.fix)));
      }
      case "answered": {
        const asked = next("decision.resolve");
        daemon.at = momentCalled(step.to);
        const { granted, picked, warnings } = step;
        return says(() =>
          asked.answer({ run: daemon.at.run, rebound: [], granted, picked, warnings }),
        );
      }
      case "acted": {
        const asked = next("run.stop", "run.close", "run.sync");
        daemon.at = momentCalled(step.to);
        return says(() => asked.answer(daemon.at.run));
      }
      case "resumed": {
        const asked = next("run.resume");
        daemon.at = momentCalled(step.to);
        const { model, warnings } = step;
        return says(() => asked.answer({ run: daemon.at.run, model, warnings }));
      }
      case "granted": {
        const asked = next("run.grant");
        daemon.at = momentCalled(step.to);
        return says(() => asked.answer({ run: daemon.at.run, granted: step.granted }));
      }
      case "interrupted":
        return says(() => next("session.interrupt").answer({ status: "interrupted" }));
      case "deleted":
        return says(() => next("run.delete").answer({ deleted: true }));
      case "started":
        return says(() =>
          next("run.start").answer({ ...daemon.at.run, id: step.run, warnings: step.warnings }),
        );
      case "keeps":
        daemon.voices.set(step.session, step.voice);
        return;
      case "hears":
        return says(() => {
          for (const frame of step.frames) {
            const topic = `run:${daemon.at.run.id}/voice`;
            daemon.push({
              kind: "run_voice",
              topic,
              run_id: daemon.at.run.id,
              message: frame,
            } as never);
          }
        });
      case "lags":
        return says(() =>
          daemon.push({
            kind: "resync_required",
            topic: `run:${daemon.at.run.id}/voice`,
          } as never),
        );
      case "chat_is": {
        // One with every answer in it is read with the answer of the next question.
        if (document.querySelector(".run-chat") && !daemon.chatIsAsked) {
          const asked = daemon.sent.length;
          await this.write(one("#run-question"), "And now?");
          await this.click(within(this.chat()).getByRole("button", { name: "Ask" }));
          daemon.sent.splice(asked);
        }
        return says(() => daemon.chatIs(step.chat));
      }
      case "chat_refuses":
        return says(() => next("side_chat.ask").refuse(refusal(step.code, step.fix)));
      default:
        return this.observe(step);
    }
  }

  private async link({ state, reason = "" }: StepOf<"link">) {
    const { queries } = this.app;
    const { daemon } = this;
    const status = { version: "0.1.0", live_runs: 1, waiting_runs: 0 };
    const maintenance = state === "maintenance" ? { maintenance_reason: reason } : {};
    daemon.answers["daemon.status"] = () => ({ ...status, ...maintenance });
    await act(async () => {
      if (state === "online") daemon.returns();
      else if (state === "resyncing") daemon.resyncs();
      else daemon.drops();
      onlineManager.setOnline(state !== "offline");
      queries.setQueryData(queryKeys.daemonStatus, { ...status, ...maintenance } as never);
    });
    return settle();
  }

  // What the page asked for.

  private taken(method: string): Asked["params"] {
    const asked = this.daemon.sent.shift();
    expect(asked?.method).toBe(method);
    return asked?.params;
  }

  private async observe(step: Step) {
    const { daemon } = this;
    switch (step.step) {
      case "reads_sent":
        expect(daemon.reads.splice(0).sort()).toEqual([...step.methods].sort());
        return;
      case "words_read": {
        const params = this.taken("decision.get");
        expect(params.text ?? undefined).toBe(step.text);
        expect(params.notes ?? []).toEqual(step.notes ?? []);
        return;
      }
      case "grant_read": {
        const { cap, node, text: written } = this.taken("run.grant_preview");
        expect({ cap, node: node ?? undefined, text: written ?? undefined }).toEqual({
          cap: step.cap,
          node: step.node,
          text: step.text,
        });
        return;
      }
      case "message_sent": {
        const { session_id, message, idempotency_key: key } = this.taken("session.steer");
        expect([session_id, message]).toEqual([step.session, step.text]);
        expect(key).toBeTruthy();
        expect(daemon.words.went(step.text, key, daemon.at)).toBe(step.again ?? false);
        return;
      }
      case "note_sent": {
        const { part, passage, text: written } = this.taken("decision.note");
        expect({ part, passage: passage ?? undefined, text: written }).toEqual({
          part: step.part,
          passage: step.passage,
          text: step.text,
        });
        return;
      }
      case "answer_sent": {
        const params = this.taken("decision.resolve");
        const { step: _, ...answer } = step;
        expect({
          decision: params.decision_id,
          option: params.option,
          text: params.text ?? undefined,
          notes: params.notes ?? [],
          answers: params.answers ?? {},
          model: params.model ?? undefined,
          outside_plan: params.outside_plan ?? undefined,
          revision: params.expected_revision,
        }).toEqual({
          text: undefined,
          notes: [],
          answers: {},
          model: undefined,
          outside_plan: undefined,
          ...answer,
        });
        return;
      }
      case "interrupt_sent": {
        const { session_id, message, idempotency_key: key } = this.taken("session.interrupt");
        expect([session_id, message ?? undefined]).toEqual([step.session, step.text ?? undefined]);
        if (step.text) daemon.words.went(step.text, key, daemon.at);
        return;
      }
      case "act_sent": {
        const { method, model, force = false } = step;
        const params = this.taken(method);
        expect({
          model: params.model ?? undefined,
          force: params.force === true,
        }).toEqual({ model, force });
        return;
      }
      case "grant_sent": {
        const { cap, amount, node } = this.taken("run.grant");
        expect({ cap, amount, node: node ?? null }).toEqual({
          cap: step.cap,
          amount: step.amount,
          node: step.node ?? null,
        });
        return;
      }
      case "start_sent": {
        const params = this.taken("run.start");
        const { id, workflow, project } = daemon.at.run;
        expect(params).toMatchObject({ follows: id, request: step.request, workflow, project });
        expect(params.idempotency_key).toBeTruthy();
        expect(params.idempotency_key === this.startKey).toBe(step.again ?? false);
        this.startKey = params.idempotency_key;
        return;
      }
      case "question_sent": {
        const { question, about } = this.taken("side_chat.ask");
        expect([question, about?.label]).toEqual([step.question, step.about]);
        return;
      }
      case "stop_chat_sent":
        this.taken("side_chat.stop");
        return;
      case "nothing_sent":
        return this.nothingSent();
      case "chat_waits":
        expect(daemon.chatWaits).toBe(step.waits);
        return;
      case "marked_opened":
        expect([...daemon.opened].sort()).toEqual([...step.places].sort());
        return;
      case "focus_on":
        return this.focusIsOn(step.at);
      case "screen_opens":
        return this.opens(step);
      default:
        return this.shows(step);
    }
  }

  nothingSent() {
    expect(this.daemon.sent.map(({ method, params }) => [method, params])).toEqual([]);
  }

  private focusIsOn(at: StepOf<"focus_on">["at"]) {
    const { activeElement } = document;
    if (at === "confirmation") {
      expect(activeElement).toBe(this.confirmation());
    } else if (this.byHand && activeElement?.tagName !== "TEXTAREA") {
      // The keyboard of the phone stays down, and the focus is where the text is.
      expect(activeElement).toBe(at === "text" ? one(".run-foot") : this.chat());
    } else {
      expect(activeElement?.id).toBe(at === "text" ? "run-message" : "run-question");
    }
  }

  private async opens({ opens }: StepOf<"screen_opens">) {
    if (opens === "runs") {
      expect(this.place).toBe("/work");
    } else if (opens === "usage") {
      const { pathname, search } = this.app.router.state.location;
      expect([pathname, search]).toEqual([RUN_ADDRESS, { record: "usage" }]);
      expect(words(one(".run-side [aria-current=true]"))).toBe("Usage");
      // What the card opened gives the focus back to its meter.
      await this.click(this.button("Close", one(".run-side > header")));
      expect(document.activeElement).toBe(one(".run-meter"));
    } else if ("run" in opens) {
      const { id, warnings = [] } = opens.run;
      expect(this.place).toBe(`/runs/${id}`);
      const done = all(".run-done .run-line", this.box()).map(words);
      expect(done).toEqual(withoutMarks(warnings));
      // What follows is about the run this one started from.
      await this.click(screen.getByRole("link", { name: "Open the run" }));
    } else {
      const { pathname, search } = this.app.router.state.location;
      expect([pathname, search]).toEqual(["/new", { follows: this.daemon.at.run.id }]);
      expect(text(screen.getByRole("status"))).toBe(opens.new_run);
    }
  }

  // What the page shows.

  private async shows(step: Step) {
    switch (step.step) {
      case "header_shows": {
        const lines = all(".run-head .run-notice > span").map(words);
        const seen = {
          title: words(screen.getByRole("heading", { level: 1, hidden: true })),
          standing: words(one(".run-head .run-status")),
          calm: words(document.querySelector(".run-head .run-calm")),
          lines,
        };
        if (!step.menu) return states(step, seen);
        const menu = (await this.menu()).map(words);
        const expected = { ...step, menu: ["Record", ...step.menu] };
        states(expected, { ...seen, menu });
        await this.user.keyboard("{Escape}");
        return settle();
      }
      case "models_open":
        expect(openPicker() !== null).toBe(step.open);
        return;
      case "meter_shows": {
        const { step: _, left, amount, ...stated } = step;
        const meter = one(".run-foot .run-meter");
        const reader = meter.getAttribute("aria-label")?.replace(/^Used /, "") ?? "";
        expect(shownMeter(meter, reader)).toMatchObject({
          ...stated,
          amount: amount.replace(" of $", " / $"),
        });
        if (left) expect(reader).toContain(left);
        return;
      }
      case "no_meter":
        expect(document.querySelector(".run-meter")).toBeNull();
        return;
      case "usage_card_shows": {
        const { step: _, meter, ...shown } = step;
        const card = this.card();
        if (meter) {
          const bar = card.querySelector("[role=meter]");
          const seen = shownMeter(card, bar?.getAttribute("aria-valuetext") ?? "");
          expect(seen).toMatchObject(meter);
        }
        const models = shown.models?.map((row) => ({ in_progress: "", ...row }));
        const plans = shown.plans?.map(({ resets_at, ...plan }) => ({
          ...plan,
          resets_at: resetsAt({ resets_at } as never, Date.now()) ?? "",
        }));
        return states(
          { step: step.step, ...shown, ...(models && { models }), ...(plans && { plans }) },
          shownUsageCard(card),
        );
      }
      case "no_usage_card":
        expect(openPicker()).toBeNull();
        return;
      case "step_amount": {
        const entry = found(document.getElementById(`entry-${step.entry}`), step.entry);
        const used = one(".run-step-used", entry);
        const meter = used.querySelector<HTMLElement>(".usage-meter");
        const seen = meter
          ? [shownMeter(meter, "").amount, levelOf(meter)]
          : [words(used), undefined];
        expect(seen).toEqual([step.says, step.level]);
        return;
      }
      case "box_shows":
        return this.boxShows(step);
      case "no_box": {
        // Between two agents the box keeps its size and says it in the place of the text.
        const text = document.querySelector<HTMLTextAreaElement>("#run-message");
        expect(text?.readOnly ?? true).toBe(true);
        expect(text?.placeholder ?? words(document.querySelector(".run-read-only"))).toBe(
          step.words,
        );
        return;
      }
      case "confirmation_shows":
        return this.confirmationShows(step);
      case "waiting_shows":
        expect(all(".run-waiting").map(shownWaiting)).toEqual(
          step.decisions.map((row) => ({ detail: "", caution: "", answerable: true, ...row })),
        );
        return;
      case "questions_show": {
        const card = one(".run-questions");
        expect(words(one(".count-filled", card))).toContain(step.answered);
        expect(all(".run-question", card).map(shownQuestion)).toEqual(step.rows);
        return;
      }
      case "outgoing_shows":
        expect(
          all(".run-thread > .run-entry:not([id])").map((entry) => ({
            text: text(one(".run-bubble", entry)),
            says: words(one(".run-under > span", entry)),
            sends_again: all("button", entry).some((button) => words(button) === SEND_AGAIN),
          })),
        ).toEqual(step.messages.map((message) => ({ sends_again: false, ...message })));
        return;
      case "thread_starts_at": {
        const under = Layout.under(step.entry);
        expect(under).toBeGreaterThanOrEqual(0);
        expect(under, "its first line is at the top of the pane").toBeLessThan(20);
        return;
      }
      case "entry_says":
        return this.entrySays(step);
      case "session_says": {
        const talk = this.talk(step.session);
        expect(await this.said(talk, step.said)).toEqual(step.said);
        const offers = all("button", talk).some((it) => words(it) === "Show what it said before");
        expect(offers).toBe(step.further_back ?? false);
        return;
      }
      case "live_line_says": {
        const line = one(LIVE_LINE, this.talk(step.session));
        expect({ does: words(one("span", line)), beat: words(one(".run-beat", line)) }).toEqual({
          does: step.does || "Working",
          beat: step.beat,
        });
        return;
      }
      case "chat_shows":
        expect(
          all(":is(.run-moved, .run-exchange)", this.chat()).map((row) =>
            row.matches(".run-moved") ? { kind: "moment", words: words(row) } : shownExchange(row),
          ),
        ).toEqual(step.rows.map(withAnswer));
        return;
      case "chat_box_shows":
        return this.chatBoxShows(step);
      default:
        throw new Error(`the driver does not run ${step.step}`);
    }
  }

  private async boxShows({ step: _, ...stated }: StepOf<"box_shows">) {
    expect(document.getElementById("run-confirmation"), "the box confirms").toBeNull();
    const box = this.box();
    const picker = box.querySelector<HTMLElement>('button[aria-label^="Recipient:"]');
    const to =
      picker?.getAttribute("aria-label")?.slice("Recipient: ".length) ??
      (words(box.querySelector(".run-to:not(.run-passing)")) || undefined);
    let recipients = to ? [to] : [];
    const sending = stated.buttons?.some(({ label }) => label === "Send");
    if (picker && (stated.recipients || sending)) {
      await this.click(picker);
      const menu = within(screen.getByRole("menu"));
      const choices = menu.getAllByRole("menuitemradio");
      recipients = choices.map(labelOf).filter((label) => label !== "Side chat");
      const selected = found(
        choices.find((item) => item.getAttribute("aria-checked") === "true"),
        "recipient",
      );
      expect(labelOf(selected)).toBe(to);
      if (sending) {
        const asks = stated.buttons?.find(({ label }) => label === "Ask in side chat");
        expect(to === "Side chat").toBe(Boolean(asks?.main));
        if (asks) expect(menu.getByRole("menuitemradio", { name: "Side chat" })).toBeTruthy();
        const interrupts = stated.buttons?.some(({ label }) => label === "Interrupt turn…");
        const interrupt = menu.queryByRole("menuitem", { name: "Interrupt turn…" });
        expect(Boolean(interrupt)).toBe(interrupts && !asks?.main);
        if (interrupt) expect(interrupt.getAttribute("aria-disabled")).not.toBe("true");
      }
      await this.user.keyboard("{Escape}");
      await settle();
    }
    // What passes in a moment stands beside whom the box writes to, and not under what it asks.
    const passing = all(".run-passing", box).map(words);
    const reads = (it: string) => it === READING_OPTIONS;
    const why = all(".run-why .run-line:not([data-tone])", box).map(words);
    const off = all(".run-why .run-line[data-tone]", box).map(words).join(" ");
    const amount = shownAmount(box);
    const seen: Record<keyof ShownBox, unknown> = {
      asks: signOf(box),
      to,
      recipients,
      done: all(".run-done .run-line", box).map(words),
      heading: words(box.querySelector(".run-asked h2")),
      leeway: words(box.querySelector(".run-leeway")),
      leeway_options: all(".run-ways .way", box).map(shownWay),
      details: [...all(".run-asked .run-line", box).map(words), ...passing.filter(reads)],
      unchecked_inputs: shownInputs(box),
      which: words(box.querySelector(".run-asked > .run-link")),
      amount: amount.amount,
      amounts: amount.amounts,
      chosen: amount.chosen,
      new_limit: shownNewLimit(box, stated.new_limit),
      may_not_fit: shownPlanFit(box, stated.may_not_fit),
      notes: all(".run-note", box).map(shownNote),
      quote: text(box.querySelector(".run-quoted .run-chip")),
      text: this.text.value,
      placeholder: this.text.placeholder,
      note: words(box.querySelector(".run-from")),
      buttons: all(".run-bar .run-button", box).map(shownButton),
      why_off: [...why, ...passing.filter((it) => !reads(it))],
      off,
    };
    const {
      asks,
      buttons: actions,
      notes,
      leeway_options: ways,
      new_limit,
      may_not_fit,
      ...rest
    } = stated;
    const buttons = sending ? actions?.filter((button) => button.main) : actions;
    // What the box asks says whom the answer is for, so nothing repeats it.
    const isSaid = to === undefined && /^(Answer|Start) /.test(stated.to ?? "");
    if (isSaid) expect(seen.heading).not.toBe("");
    states(
      {
        step: "box_shows",
        ...rest,
        ...(asks ? { asks: markOf("Asks", asks) } : {}),
        ...(isSaid ? { to: undefined } : {}),
        ...(buttons ? { buttons: buttons.map((button) => ({ ...BUTTON, ...button })) } : {}),
        ...(notes ? { notes: notes.map((note) => ({ ...NOTE, ...note })) } : {}),
        ...(ways ? { leeway_options: ways.map((way) => ({ ...WAY, ...way })) } : {}),
        ...(new_limit ? { new_limit: { ...NEW_LIMIT, ...new_limit } } : {}),
        ...(may_not_fit ? { may_not_fit: { ...PLAN_FIT, ...may_not_fit } } : {}),
      } as { step: "box_shows" },
      seen,
    );
  }

  private confirmationShows(step: StepOf<"confirmation_shows">) {
    const at = this.confirmation();
    const main = one(".run-bar [data-main]", at);
    const said = all(".run-to-sign > .run-line", at).map(text);
    // The answers stand under the lines, and nothing but their order parts them.
    const answersStart = said.length - (step.answers?.length ?? 0);
    const signs = one(".run-signs", at);
    const readsAgain = words(main) === READ_AGAIN;
    const seen: Record<keyof ShownConfirmation, unknown> = {
      title: words(one("h2", at)),
      lines: said.slice(0, answersStart),
      answers: said.slice(answersStart),
      unchecked_inputs: shownInputs(at),
      notes: all(".run-going", at).map((note) => {
        const [goes, warning] = all(".run-line", note).map(words);
        return {
          place: words(one("small", note)),
          words: text(one("p:not(.run-line)", note)),
          goes,
          ...(warning === undefined ? {} : { warning }),
        };
      }),
      unopened: all(".run-unopened li", at).map(words),
      accepted: at.querySelector<HTMLInputElement>(".run-unopened input")?.checked ?? false,
      new_limit: shownNewLimit(at, step.new_limit),
      limit: shownLimit(at, step.limit),
      signs: words(one("p", signs)),
      confirm: words(main),
      blocked: words(signs.querySelector("p:last-child")),
      reads_again: readsAgain,
      refused: words(signs.querySelector("[role=alert]")),
    };
    const { limit, new_limit } = step;
    const stated = {
      ...step,
      ...(new_limit && { new_limit: { ...NEW_LIMIT, ...new_limit } }),
      ...(limit && {
        limit: {
          amounts: [],
          chosen: "",
          ...limit,
          new_limit: { ...NEW_LIMIT, ...limit.new_limit },
        },
      }),
    };
    states(stated, seen);
    const off = main.getAttribute("aria-disabled") === "true";
    if (step.blocked !== undefined && !readsAgain) expect(off).toBe(step.blocked !== "");
  }

  private entrySays({ entry: id, lines }: StepOf<"entry_says">) {
    const entry = found(document.getElementById(`entry-${id}`), id);
    const facts = all("dl > div", entry).map((row) => all("dt, dd", row).map(words).join(" "));
    // The count of the visits stands between the name and its words, which the script has together.
    const read = entry.cloneNode(true) as HTMLElement;
    for (const pill of all(".visits-pill", read)) pill.remove();
    // A card shows its total as a fraction with its exceptions, and has the sentence as its name.
    const named = all(".run-card", entry).map((card) => card.getAttribute("aria-label") ?? "");
    const said = [...facts, ...named, words(read)];
    for (const line of lines) {
      expect(
        said.some((it) => it.includes(line)),
        `${line} in ${said.join(" | ")}`,
      ).toBe(true);
    }
    if (lines.length === 0) expect(all(".run-under", entry).map(words)).toEqual([]);
    const outcome = this.daemon.at.thread.entries.find((it) => it.id === id)?.body;
    if (outcome?.kind === "outcome") expect(facts).toEqual(lines);
  }

  /**
   * What a session said, as `expected` tells it. A group of calls that rests folded opens to be
   * read and closes again, and one of an agent at work leaves to its live line what it runs. A
   * relay opens to be read too.
   */
  private async said(talk: HTMLElement, expected: readonly ShownSaid[]): Promise<ShownSaid[]> {
    const said: ShownSaid[] = [];
    const pieces = all(".run-said > [data-row]", talk);
    for (const [at, piece] of pieces.entries()) {
      const along = piece.parentElement?.dataset.along as Along | undefined;
      const beside = along ? { along } : {};
      if (piece.matches(".run-relay")) {
        said.push(await this.relay(piece, found(along, "how far the line of a relay goes")));
        continue;
      }
      if (piece.matches(".run-prose")) {
        const { said: text_, by } = signedBy(piece);
        said.push({ kind: "prose", text: text_, ...(by ? { by } : {}), ...beside });
        continue;
      }
      if (piece.matches(".run-output")) {
        said.push({ kind: "output", text: text(piece), ...beside });
        continue;
      }
      const summary = piece.querySelector<HTMLElement>(":scope > button");
      const folded = summary?.getAttribute("aria-expanded") === "false";
      const told = expected[at];
      const running =
        told?.kind === "tools" ? told.calls.filter((it) => it.status === "running") : [];
      if (summary && folded) await this.click(summary);
      const calls = all(".run-call", piece).map(shownCall);
      if (summary && folded) await this.click(summary);
      const live = words(talk.querySelector(LIVE_LINE));
      const isLive = running.filter(
        ({ about }) => live.includes(about) && !calls.some((call) => call.about === about),
      );
      said.push({
        kind: "tools",
        summary: words(summary),
        folded,
        calls:
          told?.kind === "tools"
            ? told.calls.flatMap((it) => (isLive.includes(it) ? [it] : calls.splice(0, 1)))
            : calls,
        ...beside,
      });
    }
    return said;
  }

  /** A relay, which rests closed: it opens to say why, and closes again. */
  private async relay(relay: HTMLElement, along: Along): Promise<ShownSaid> {
    const button = one("button", relay);
    expect(button.getAttribute("aria-expanded")).toBe("false");
    const spoken = words(one(".model-figure", button));
    const label = words(one(".run-relay-label", button));
    expect(button.getAttribute("aria-label")).toBe(`${spoken}, ${label}`);
    await this.click(button);
    const why = one("p:not([hidden])", relay);
    const link = why.querySelector("a");
    const said = words(why);
    await this.click(button);
    const list = link && new URL(link.href).searchParams.get("takes_over_from");
    return {
      kind: "relay",
      models: spoken.replaceAll(" then ", " → ").replaceAll(" and ", " + "),
      label,
      sentence: said.slice(0, said.length - words(link).length).trim(),
      ...(list ? { choose: list } : {}),
      along,
    };
  }

  private chatBoxShows(step: StepOf<"chat_box_shows">) {
    const chat = this.chat();
    const cost = one(".run-cost", chat);
    const isOff = cost.dataset.off === "true";
    const seen = {
      about: text(chat.querySelector(".run-ask .run-chip")),
      text: one<HTMLTextAreaElement>("#run-question", chat).value,
      suggestions: all(".run-suggestions > button", chat).map(words),
      off: isOff ? words(cost) : "",
      can_ask: within(chat).getByRole("button", { name: "Ask" }).ariaDisabled !== "true",
      cost: isOff || !words(cost) ? CHAT_COST : shownChatCost(cost),
    };
    states({ ...step, ...(step.cost && { cost: { ...CHAT_COST, ...step.cost } }) }, seen);
  }
}

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));

afterEach(() => {
  cleanup();
  offScreen();
});

describe.each(WAYS)("the window of a run, by its script, on $name", ({ byHand }) => {
  it.each(SCRIPT.cases)("$name", async (scriptCase) => {
    const sight = onScreen({ byHand });
    new Layout();
    const driver = new Driver(scriptCase, byHand, sight);
    await settle();
    for (const [at, step] of scriptCase.steps.entries()) {
      try {
        await driver.take(step);
      } catch (error) {
        if (error instanceof Error) {
          error.message = `step ${at + 1}, ${JSON.stringify(step)}: ${error.message}`;
        }
        throw error;
      }
    }
    driver.nothingSent();
  });
});
