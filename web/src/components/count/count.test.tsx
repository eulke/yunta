// @vitest-environment jsdom
// What a person sees and hears of a sign, of a total and of the visits of a step.
//
// Reached by: `crates/domain/src/mark.rs`, `crates/testkit/data/run_words.json`.

import { readFileSync } from "node:fs";
import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { breakdownOf } from "../../lib/breakdown";
import { marked } from "../../lib/marks";
import { MARK_WORDS, type Mark, type VisitsSign } from "../../protocol/generated";
import { useCardOnFocus, WithCard } from "./CountCard";
import { Sign } from "./Sign";
import { Filled, Part } from "./Total";
import { Visits, VisitsWithin } from "./Visits";

afterEach(cleanup);

const card = () => document.querySelector(".count-card");
/** The drawings of the card, which tell how each part stands to who sees it. */
const drawn = () =>
  [...document.querySelectorAll(".count-card .sign")].map((sign) => sign.innerHTML);

const INKS = {
  danger: "rgb(255, 0, 0)",
  warning: "rgb(255, 165, 0)",
  accent: "rgb(0, 0, 255)",
  success: "rgb(0, 128, 0)",
  muted: "rgb(128, 128, 128)",
};

const AT_WORK: VisitsSign = {
  total: 4,
  title: "Visit 4",
  parts: [{ mark: "sent_back", count: 3, said: "sent back 3 times before" }],
};

/** A step whose whole row is one control. */
function Row({ onPress }: { onPress: () => void }) {
  const { held, control } = useCardOnFocus();
  return (
    <button type="button" onClick={onPress} {...control}>
      check
      <VisitsWithin sign={AT_WORK} held={held} />
    </button>
  );
}

const step = (kind: "done" | "failed" | "running" | "pending") => marked("PlanStepState", { kind });
const STEPS = breakdownOf([
  step("done"),
  marked("PlanStepState", { kind: "waiting", on: "failure" }),
  step("done"),
]);

describe("the sign of a mark", () => {
  it("has a drawing of its own for each, solid only while an answer is missing", () => {
    const marks = Object.keys(MARK_WORDS) as Mark[];
    const drawings = marks.map((mark) => {
      const { container, unmount } = render(<Sign of={mark} />);
      const drawing = container.innerHTML.replaceAll(/"[^"]*_r_[^"]*"/g, "");
      const solid = container.querySelector("mask") !== null;
      expect(container.querySelector("svg")?.getAttribute("aria-hidden")).toBe("true");
      unmount();
      return { mark, drawing, solid };
    });
    expect(new Set(drawings.map(({ drawing }) => drawing)).size).toBe(marks.length);
    expect(drawings.filter(({ solid }) => solid).map(({ mark }) => mark)).toEqual([
      "failed_needs_you",
      "needs_you",
    ]);
  });

  it("has the tone the terminal and the desktop give it, and none where the thing is over", () => {
    const { marks } = JSON.parse(readFileSync("../crates/testkit/data/run_words.json", "utf8")) as {
      marks: { mark: Mark; tone: keyof typeof INKS }[];
    };
    const sheet = document.createElement("style");
    // The document of a test has no tokens, so each one stands here for a color of its own.
    sheet.textContent = readFileSync("src/components/count/count.css", "utf8")
      .replaceAll(/var\(--s-tone-(\w+)-fg\)/g, (_, tone: keyof typeof INKS) => INKS[tone])
      .replaceAll("var(--s-ink-muted)", INKS.muted);
    document.head.append(sheet);
    const inkOf = (mark: Mark, plain: boolean) => {
      const { container, unmount } = render(<Sign of={mark} plain={plain} />);
      const { color } = getComputedStyle(container.querySelector("svg") as SVGElement);
      unmount();
      return color;
    };
    for (const { mark, tone } of marks) {
      expect([mark, inkOf(mark, false)]).toEqual([mark, INKS[tone]]);
      expect([mark, inkOf(mark, true)]).toEqual([mark, getComputedStyle(document.body).color]);
    }
    sheet.remove();
  });
});

describe("the visits of a step", () => {
  it("say the whole sentence once in the name of the count, which has the number on it", async () => {
    const user = userEvent.setup();
    render(<Visits sign={AT_WORK} />);
    const says = { name: "Visit 4: sent back 3 times before", description: "" };
    expect(screen.getByRole("button", says).textContent).toBe("4");
    await user.tab();
    expect(card()?.textContent).toContain("sent back 3 times before");
    screen.getByRole("button", says);
    expect(screen.getAllByText(/sent back 3 times before/)).toHaveLength(1);
    expect(screen.queryByRole("tooltip")).toBeNull();
  });

  it("paint nothing on a step the run did not come back to", () => {
    const { container } = render(<Visits sign={undefined} />);
    expect(container.childElementCount).toBe(0);
  });

  it("open their card on a press, as a finger asks, and Escape closes it", async () => {
    const user = userEvent.setup({ pointerEventsCheck: 0 });
    render(<Visits sign={AT_WORK} />);
    await user.pointer([
      { keys: "[TouchA]", target: screen.getByRole("button") },
      { keys: "[/TouchA]" },
    ]);
    expect(card()).not.toBeNull();
    await user.keyboard("{Escape}");
    expect(card()).toBeNull();
  });

  it("open the card inside another control while the keyboard is on it", async () => {
    const user = userEvent.setup();
    const press = vi.fn();
    render(<Row onPress={press} />);
    await user.tab();
    screen.getByRole("button", { name: /^check ?\. Visit 4: sent back 3 times before\.$/ });
    expect(card()).not.toBeNull();
    await user.keyboard("{Escape}");
    expect(card()).toBeNull();
  });

  it("close the card with a press of that control, which shows something under it", async () => {
    const user = userEvent.setup();
    const press = vi.fn();
    render(<Row onPress={press} />);
    await user.tab();
    expect(card()).not.toBeNull();
    await user.keyboard("{Enter}");
    expect(press).toHaveBeenCalledOnce();
    expect(card()).toBeNull();
  });

  it("come and go without a change to the control they are on, or to who has the focus", async () => {
    const user = userEvent.setup();
    const stop = (sign: VisitsSign | null) => (
      <WithCard card={sign}>
        <button type="button">check</button>
      </WithCard>
    );
    const { rerender } = render(stop(null));
    await user.tab();
    const control = screen.getByRole("button");
    rerender(stop(AT_WORK));
    expect(document.activeElement).toBe(control);
    expect(card()).toBeNull();
    rerender(stop(null));
    expect(document.activeElement).toBe(control);
  });

  it("stay closed when they come back, though their card was open when they went", async () => {
    const user = userEvent.setup();
    const stops = (sign: VisitsSign | null) => (
      <>
        <WithCard card={sign}>
          <button type="button">check</button>
        </WithCard>
        <button type="button">publish</button>
      </>
    );
    const { rerender } = render(stops(AT_WORK));
    await user.tab();
    expect(card()).not.toBeNull();
    rerender(stops(null));
    await user.tab();
    rerender(stops(AT_WORK));
    expect(card()).toBeNull();
  });
});

describe("a total that fills up", () => {
  it("begins its name with what a person reads on it, and says every part of its card", async () => {
    const user = userEvent.setup();
    const { container } = render(<Filled counts={STEPS} noun={["step", "steps"]} />);
    const fraction = screen.getByRole("button", { name: "2/3 steps done, 1 failed" });
    expect(container.querySelector("[aria-hidden=true][data-mark=failed_needs_you]")).toBeTruthy();
    expect(fraction.dataset.full).toBe("false");
    await user.tab();
    expect(card()?.querySelector("b")?.textContent).toBe("3 steps");
    expect(card()?.textContent).toMatch(/1 failed.*2 done/);
    expect(drawn()).toHaveLength(2);
    await user.keyboard("{Escape}");
    expect(card()).toBeNull();
  });

  it("writes its noun where nothing beside it has it, and the one thing by its own", () => {
    render(<Filled named counts={breakdownOf([step("done")])} noun={["step", "steps"]} />);
    const fraction = screen.getByRole("button", { name: "1/1 step done" });
    expect(fraction.dataset.full).toBe("true");
  });

  it("counts what it is told to where its things do not end in done", () => {
    const answers = breakdownOf([step("done"), step("pending"), step("running")]);
    render(<Filled alone counts={answers} noun={["question", "questions"]} done="answered" />);
    screen.getByRole("button", { name: "1/3 questions answered, 1 working now, 1 not started" });
  });
});

it("a part takes the color of its mark, and none once nobody has to do anything about it", () => {
  const part = { mark: "failed", word: "failed", count: 1200 } as const;
  const { container, rerender } = render(<Part of={part} />);
  const toned = () => (container.firstElementChild as HTMLElement).dataset.toned;
  expect(container.textContent).toBe("1,200 failed");
  expect(toned()).toBe("true");
  rerender(<Part of={part} plain />);
  expect(toned()).toBe("false");
});
