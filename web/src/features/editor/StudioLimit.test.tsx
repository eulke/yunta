// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { type ComponentProps, useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { meterOf } from "../../components/usageCases";
import type { WasmGraphNode, WorkflowEditOp } from "../../lib/domainWasm";
import type { Meter, PastSessionUsage, WorkflowUsageView } from "../../protocol/generated";
import { type LimitDraft, StudioLimit } from "./StudioLimit";

const SORT = { id: "sort", kind: "agent" } as WasmGraphNode;

function sessions(meters: Meter[]): PastSessionUsage[] {
  return meters.map((meter, at) => ({ run: `r${at}`, session: `s${at}`, started_at: at, meter }));
}

function cost(amount: string): Meter {
  return { ...meterOf("no_limit"), spent: { cost: amount, tokens: 1_000 } };
}

const PAST: WorkflowUsageView = {
  runs: [{ run: "r1", started_at: 1, status: "finished", meter: cost("3.945") }],
  steps: [
    {
      node: "sort",
      sessions: sessions(["0.1", "0.12", "0.2", "0.22", "0.38", "0.43"].map(cost)),
    },
  ],
};

function Opened(
  props: Pick<ComponentProps<typeof StudioLimit>, "node" | "saved" | "past" | "apply">,
) {
  const [draft, setDraft] = useState<LimitDraft | null>(null);
  return <StudioLimit {...props} disabled={false} draft={draft} setDraft={setDraft} />;
}

function open(
  node: WasmGraphNode | null,
  saved: Partial<Record<"max_cost" | "max_tokens", string>> = {},
  past: WorkflowUsageView | null = PAST,
) {
  const edits: (WorkflowEditOp | undefined)[][] = [];
  render(
    <Opened
      node={node}
      saved={{ max_cost: "", max_tokens: "", ...saved }}
      past={past}
      apply={(...applied) => {
        edits.push(applied.filter((edit) => edit !== undefined));
        return true;
      }}
    />,
  );
  return edits;
}

const write = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
const apply = () => fireEvent.click(screen.getByRole("button", { name: "Apply" }));

afterEach(cleanup);

describe("the limit of a step in Studio", () => {
  it("writes a cost and tokens together, and takes away the one left empty", () => {
    const edits = open(SORT, { max_cost: "$0.50" });
    expect(screen.queryByRole("button", { name: "Apply" })).toBeNull();
    write("sort: Tokens limit", "2,000,000");
    write("sort: Cost limit", "");
    apply();
    expect(edits).toEqual([
      [
        { op: "remove_key", node: "sort", key: "max_cost" },
        { op: "set_key", node: "sort", key: "max_tokens", value: "2M" },
      ],
    ]);
  });

  it("limits the workflow at its top", () => {
    const edits = open(null, {}, null);
    write("this workflow: Cost limit", "25");
    apply();
    expect(edits).toEqual([[{ op: "set_key", node: null, key: "max_cost", value: "$25" }]]);
    expect(screen.queryByRole("figure")).toBeNull();
  });

  it("does not apply an amount it cannot read, and forgets it on Escape", () => {
    const edits = open(SORT, { max_cost: "$0.50" });
    write("sort: Cost limit", "half");
    expect(screen.getByRole("alert").textContent).toBe("Write dollars, such as 25 or 0.50.");
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Apply" }).disabled).toBe(true);
    fireEvent.submit(screen.getByLabelText("sort: Cost limit"));
    fireEvent.keyDown(screen.getByLabelText("sort: Cost limit"), { key: "Escape" });
    expect(screen.getByLabelText<HTMLInputElement>("sort: Cost limit").value).toBe("0.50");
    expect(edits).toEqual([]);
  });

  it("draws what its last sessions cost beside the limit a person writes", () => {
    open(SORT, { max_cost: "$0.50" });
    const strip = within(screen.getByRole("figure"));
    expect(screen.getByRole("figure").textContent).toContain("What sort cost the last 6 times.");
    expect(strip.getByRole("img").getAttribute("aria-label")).toBe(
      "$0.10 to $0.43, and the limit is $0.50",
    );
    const dots = [...strip.getByRole("img").querySelectorAll("i")];
    expect(dots.map((dot) => dot.title)).toEqual([
      "$0.10",
      "$0.12",
      "$0.20",
      "$0.22",
      "$0.38",
      "$0.43",
    ]);
    const place = (each: HTMLElement | null) => Number.parseFloat(each?.style.left ?? "");
    const limit = () => strip.getByRole("img").querySelector<HTMLElement>(".past-limit");
    expect(place(limit())).toBeGreaterThan(place(dots.at(-1) ?? null));
    write("sort: Cost limit", "0.15");
    expect(strip.getByRole("img").getAttribute("aria-label")).toContain("the limit is $0.15");
    expect(place(limit())).toBeLessThan(place(dots.at(-1) ?? null));
  });

  it("counts tokens beside a limit in tokens, and when nobody knows the cost", () => {
    open(SORT, { max_tokens: "2M" });
    expect(
      screen.getAllByRole("figure").map((each) => each.querySelector("figcaption")?.textContent),
    ).toEqual(["What sort cost the last 6 times.", "What sort used the last 6 times."]);
    cleanup();
    open(
      SORT,
      {},
      { runs: [], steps: [{ node: "sort", sessions: sessions([meterOf("unpriced")]) }] },
    );
    expect(screen.getByRole("figure").textContent).toBe(
      "4.10M tokensWhat sort used the last time.",
    );
  });
});
