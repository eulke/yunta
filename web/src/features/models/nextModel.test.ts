// What the model a stopped run goes on with does by itself, besides what its script proves.
// `crates/render/src/next_model.rs` has its twin, with these tests and more.

import { expect, it } from "vitest";
import type { RunView, StoppedSessionView } from "../../protocol/generated";
import { NextModel, sameModelButton } from "./nextModel";
import { PICKER_SCRIPT } from "./pickerScript";

const { now } = PICKER_SCRIPT;

const STOPPED: StoppedSessionView = {
  step: "sort",
  runner: "triage",
  provider: "claude",
  model: {
    provider: "claude",
    cli: "claude",
    id: "claude-haiku-5-5",
    name: "Haiku 5.5",
    effort: "low",
  },
};

it("keeps the stopped runner while its reviewer picks a model on another provider", () => {
  const model = new NextModel({ ...STOPPED, role: "reader", icon: "owl", model: undefined });
  expect(model.pill()).toMatchObject({ runner: "triage", icon: "owl", cli: null });
  model.open();
  model.modelsListed("never", PICKER_SCRIPT.lists);
  model.act({ kind: "pick", picks: { provider: "codex", id: "gpt-6.2-sol" } });
  model.close();
  expect(model.pill()).toMatchObject({ runner: "triage", icon: "owl", cli: "codex" });
  expect(model.pick()).toMatchObject({ runner: "reader", step: "sort", model: "gpt-6.2-sol" });
});

it("says that a failed step is tried again and one that was cut goes on", () => {
  const failed = (visit: number) => ({ node: "sort", visit, at: now, kind: "session" });
  const button = (run: object) =>
    sameModelButton({
      route: {
        nodes: [
          { path: "sort", kind: "agent", in_walk: true, standing: { kind: "running" }, visits: 2 },
        ],
      },
      stopped_on: STOPPED,
      stop_reason: { kind: "person" },
      ...run,
    } as RunView);
  expect(button({ failures: [failed(1)] }), "its second try was going on").toBe("Resume");
  expect(button({ failures: [failed(1), failed(2)] })).toBe("Retry");
  expect(button({ stop_reason: { kind: "provider_limit", come_back_at: now } })).toBe("Retry");
});

it("offers the model in use alone before the first lists", () => {
  const model = new NextModel(STOPPED);
  expect(model.open()).toBe("never");
  const view = model.view(now);
  const sections = view?.sections.map(({ name, status, rows }) => [
    name,
    status,
    rows.map(({ label, tag, picked }) => [label, tag, picked]),
  ]);
  expect(sections).toEqual([["Claude Code", "Checking…", [["Haiku 5.5", "Was in use", true]]]]);
  expect(view?.footer.checked).toBe("Checking…");
});
