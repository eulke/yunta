// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import type { Meter } from "../protocol/generated";
import { UsageBar, UsageMeter } from "./UsageMeter";
import { meterOf } from "./usageCases";

afterEach(cleanup);

function widths(): Record<string, string> {
  const bar = screen.getByRole("meter");
  return Object.fromEntries(
    Array.from(bar.children, (part) => {
      const { flexBasis, left } = (part as HTMLElement).style;
      return [part.getAttribute("data-part"), flexBasis || left];
    }),
  );
}

describe("a meter", () => {
  it("draws nothing at all when there is nothing to say", () => {
    for (const none of [null, undefined]) {
      const { container } = render(<UsageMeter of={none} />);
      expect(container.innerHTML).toBe("");
    }
  });

  it("draws each part in proportion to the limit, the surest first", () => {
    render(<UsageMeter of={meterOf("reserved")} />);
    expect(widths()).toEqual({
      spent: "34%",
      in_progress: "10.56%",
      reserved: "16%",
      left: "",
    });
  });

  it("is a meter for who hears it, in the words of the daemon and never over its limit", () => {
    render(<UsageMeter of={meterOf("passed")} name="Used today" />);
    const bar = screen.getByRole("meter", { name: "Used today" });
    expect(bar.getAttribute("aria-valuetext")).toBe("$26.45 of $25, $1.45 over");
    expect(bar.getAttribute("aria-valuenow")).toBe(bar.getAttribute("aria-valuemax"));
  });

  it("puts a mark where the limit is only once it is passed", () => {
    render(<UsageMeter of={meterOf("near")} />);
    expect(widths()).not.toHaveProperty("limit");
    cleanup();
    render(<UsageMeter of={meterOf("passed")} />);
    expect(widths()).toEqual({ spent: "100%", limit: "94.53%" });
  });

  it("marks where the limit was before it rose, on what the new one holds", () => {
    render(<UsageBar of={meterOf("near")} was={12_500_000} />);
    expect(widths()).toMatchObject({ was: "50%", left: "" });
  });

  it("leaves room at the end of what has not reached its limit", () => {
    const almost: Meter = {
      ...meterOf("near"),
      bar: { spent: 24_999_999, in_progress: 0, reserved: 0, limit: 25_000_000 },
    };
    render(<UsageMeter of={almost} />);
    expect(widths()).toHaveProperty("left");
  });

  it("goes with a sign beside its color, and none while the limit is far", () => {
    const signs = (state: Parameters<typeof meterOf>[0]) => {
      const { container } = render(<UsageMeter of={meterOf(state)} />);
      const sign = container.querySelector(".usage-mark")?.getAttribute("data-level") ?? null;
      cleanup();
      return sign;
    };
    expect([signs("normal"), signs("near"), signs("passed")]).toEqual([null, "near", "reached"]);
  });

  it("says the figure with more weight than the limit and what has no price", () => {
    const strong = (state: Parameters<typeof meterOf>[0]) => {
      const { container } = render(<UsageMeter of={meterOf(state)} />);
      const words = container.querySelector(".usage-words");
      const said = [words?.textContent, words?.querySelector("b")?.textContent];
      cleanup();
      return said;
    };
    expect(strong("normal")).toEqual(["$3.95 of $25", "$3.95"]);
    expect(strong("missing")).toEqual(["at least $26.45", "$26.45"]);
    expect(strong("unpriced")).toEqual(["4.10M tokens no price", "4.10M tokens"]);
    expect(strong("mixed")).toEqual(["$16.75 + 2.10M tokens", "$16.75"]);
    expect(strong("hidden")).toEqual(["89% of its limit", "89%"]);
  });

  it("has no bar without a limit, and is still heard", () => {
    render(<UsageMeter of={meterOf("mixed")} />);
    expect(screen.queryByRole("meter")).toBeNull();
    expect(screen.getByText("Used $16.75 and 2.10M tokens with no price")).toBeTruthy();
  });

  it("says what is left in a block alone", () => {
    render(<UsageMeter of={meterOf("near")} size="block" />);
    expect(screen.getByText("$2.69 left")).toBeTruthy();
    cleanup();
    render(<UsageMeter of={meterOf("near")} />);
    expect(screen.queryByText("$2.69 left")).toBeNull();
  });

  it("puts the sign of a block beside what is left, and has one of them alone", () => {
    const { container } = render(<UsageMeter of={meterOf("near")} size="block" />);
    const signs = [...container.querySelectorAll(".usage-mark")];
    expect(signs.map((sign) => sign.parentElement?.textContent)).toEqual(["$2.69 left"]);
  });

  it("draws what may still come after what is certain", () => {
    render(<UsageBar of={meterOf("normal")} expected={42_000_000} />);
    const drawn = widths();
    expect(Object.keys(drawn)).toEqual(["spent", "expected", "limit"]);
  });
});
