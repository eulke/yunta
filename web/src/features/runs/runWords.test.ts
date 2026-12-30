// What the evidence and the record say, beside what the terminal and the desktop say of the same
// runs. `yunta-render` writes `run_words.json` from its own functions, so a sentence that changes
// on one side alone fails here or there.
//
// Reached by: `crates/testkit/data/`, `crates/render/src/run_window/`, `crates/domain/src/code_folds.rs`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { codeReaderFromDisk } from "../../lib/codeReaderFromDisk";
import { resumes } from "../../lib/format";
import { type Marked, marked, markWord, SCREEN_MARKS, type StateSet } from "../../lib/marks";
import { ordinal } from "../../lib/visits";
import type {
  BaseCriterionView,
  ChangedLine,
  DecisionView,
  Event,
  Mark,
  PlanCard,
  PlanStep,
  RunPlan,
  RunTarget,
  RunThread,
  RunView,
  ThreadEntry,
} from "../../protocol/generated";
import { alone, figureOf, plainFigure, stepAgents } from "../models/relay";
import { earlierRow, isVisit, visitsSay } from "./earlier";
import * as evidence from "./evidenceWords";
import { SIGNS } from "./plan/card";
import * as record from "./recordWords";
import { checksFailed, namedDecision, runGroup, runGroupSays, runStands } from "./runView";
import { RunWindow } from "./runWindow";
import { stepsBlock } from "./runWindowPlan";
import { TOKEN_KINDS } from "./usageWords";

interface State {
  readonly state: string;
  readonly run: RunView;
  readonly thread: RunThread;
  readonly decision: DecisionView | null;
  readonly plan: RunPlan | null;
}
type Json = Readonly<Record<string, unknown>>;
type RunWords = Json & { readonly state: string };
interface Words {
  readonly runs: readonly RunWords[];
  readonly judged: readonly { readonly criterion: BaseCriterionView; readonly says: string }[];
  readonly locations: {
    readonly task: PlanStep;
    readonly at: readonly { readonly location: string; readonly is_of_it: boolean }[];
  };
  readonly proof_files: {
    readonly read: Pick<RunPlan, "plan" | "base_criteria" | "proof_files">;
    readonly steps: readonly { readonly step: string; readonly files: readonly string[] }[];
  };
  readonly rounds: readonly {
    readonly decision: DecisionView;
    readonly entries: readonly ThreadEntry[];
    readonly round: Json;
  }[];
  readonly usage: readonly { readonly run: RunView; readonly usage: Json }[];
  readonly steps: readonly { readonly run: RunView; readonly steps: readonly Json[] }[];
  readonly receipts: readonly {
    readonly standing: record.ReceiptStanding;
    readonly says: string;
    readonly explains: readonly Json[];
  }[];
  readonly targets: readonly {
    readonly target: RunTarget;
    readonly reads: string;
    readonly writes: string;
  }[];
  readonly events: readonly { readonly event: Event["body"]; readonly says: string }[];
  readonly failures: readonly { readonly run: RunView; readonly says: string }[];
  readonly sentences: Readonly<Record<string, string>>;
  readonly headings: Readonly<Record<string, string>>;
  readonly signs: Readonly<Record<string, string>>;
  readonly resumes: readonly {
    readonly at: number;
    readonly now: number;
    readonly zone: string;
    readonly says: string;
  }[];
  readonly marks: readonly { readonly mark: Mark; readonly word: string; readonly tone: string }[];
  /** The states that a screen works out for itself, by the name of their type. */
  readonly states: Readonly<Record<keyof typeof SCREEN_MARKS, Readonly<Record<string, Marked>>>>;
  readonly code: readonly CodeCase[];
}
type CodeCase = { readonly name: string; readonly in_sight: readonly number[] } & {
  readonly folds: readonly Json[];
} & (
    | { readonly kind: "proof"; readonly path: string; readonly text: string }
    | { readonly kind: "planned"; readonly text: string; readonly lines: readonly Json[] }
    | { readonly kind: "change"; readonly lines: readonly ChangedLine[] }
  );

function recorded<T>(name: string): T {
  const data = join(dirname(fileURLToPath(import.meta.url)), "../../../../crates/testkit/data");
  return JSON.parse(readFileSync(join(data, name), "utf8"));
}

const states = recorded<readonly State[]>("run_thread.json");
const words = recorded<Words>("run_words.json");

const bodies = (entries: readonly ThreadEntry[]) => entries.map(({ body }) => body);

function planSays(plan: RunPlan, entries: readonly ThreadEntry[]) {
  const open = evidence.findingsOf(entries).filter(({ settled }) => !settled);
  return {
    tasks: plan.plan.steps.map((task) => ({
      task: task.id,
      criteria: evidence.provesOf(task, plan),
      proof_files: evidence.proofFilesOf(task, plan),
      findings: open.filter((one) => evidence.isAbout(one.location, task)).map(({ id }) => id),
    })),
  };
}

function findingsSay(entries: readonly ThreadEntry[]) {
  return evidence.findingsOf(entries).map((finding) => {
    const place = evidence.placeIn(entries, finding);
    return {
      id: finding.id,
      severity: finding.severity,
      beside: evidence.besideSays(finding),
      place: place && { path: place.path, line: place.lines?.start ?? null },
    };
  });
}

/** The facts as every screen has them. What a total counts is how the web names its button. */
function factsSay(facts: readonly record.RecordFact[]) {
  return facts.map((fact) => ("filled" in fact ? { name: fact.name, filled: fact.filled } : fact));
}

function usageSays(run: RunView) {
  const sessions = record.bySession(run);
  return {
    show_all: record.showAll(sessions.length),
    sessions: sessions.map(({ session, about, marks, cost, counts, title, lines }) => ({
      session: session.id,
      about,
      marks,
      figure: plainFigure(figureOf(alone(session))),
      cost,
      counts: TOKEN_KINDS.map(({ kind, name }) => ({ name, tokens: counts[kind] })),
      title,
      lines,
    })),
  };
}

/** Where each step of the rail goes: its last row, and the entry that shows it. */
function stopsGoTo(run: RunView, thread: RunThread) {
  const window = new RunWindow(run.id, "approver", "screen");
  window.runRead(run, 0);
  window.threadRead(thread);
  return Object.fromEntries(
    run.route.nodes.map(({ path }) => {
      const row = window.entryOf(path);
      return [path, { row, in: row === null ? null : (window.rowOf(row)?.id ?? null) }];
    }),
  );
}

/** What each row says of the visits before it, and the rows it opens. */
function rowsSay(entries: readonly ThreadEntry[]) {
  return entries.flatMap(({ id, body }) => {
    const says = isVisit(body) ? visitsSay(body) : null;
    if (!isVisit(body) || says === null) return [];
    const inside = body.inside ?? [];
    return [
      {
        row: id,
        says,
        inside: inside.map((held) => ({ row: held.id, ...earlierRow(held.body, body) })),
      },
    ];
  });
}

/** What a list of runs says of this one, and the decision it is named by. */
function listed(run: RunView) {
  return {
    group: runGroupSays(runGroup(run)),
    ...runStands(run),
    named_by: namedDecision(run)?.id ?? null,
  };
}

function stepsSay(run: RunView, thread: Pick<RunThread, "entries" | "visits">) {
  return record.stepsInOrder(run).map((step) => ({
    step: step.path,
    says: record.stepSays(run, step),
    visits: record
      .visitsOf(thread, step.path)
      .map(({ number, went, more }) => [ordinal(number), went, ...more].join(" · ")),
    agents: stepAgents(run.sessions, step).map(({ role, figure }) => ({
      role,
      figure: plainFigure(figure),
    })),
    decisions: run.decisions
      .filter(({ node }) => node === step.path)
      .map((one) => ({ decision: one.id, says: record.decisionCame(one, thread.entries) })),
  }));
}

/** What a list says of each open decision about the checks. */
function failuresSay(run: RunView) {
  return run.decisions.flatMap((decision) => {
    const says = decision.open ? checksFailed(decision) : null;
    return says === null ? [] : [{ decision: decision.id, says }];
  });
}

describe("the words of a recorded run", () => {
  it("covers every state", () => {
    expect(words.runs.map(({ state }) => state)).toEqual(states.map(({ state }) => state));
  });

  it.each(states)("are the same on $state", ({ state, run, thread, decision, plan }) => {
    const { entries } = thread;
    expect({
      state,
      plan: plan && planSays(plan, entries),
      findings: findingsSay(entries),
      round: decision && evidence.roundBefore(decision, entries),
      recovery:
        bodies(entries)
          .map((body) => (body.kind === "decision" ? evidence.recoverySays(body) : []))
          .find(({ length }) => length > 0) ?? [],
      failures: failuresSay(run),
      usage: usageSays(run),
      progress: factsSay(record.stepsFacts(run)),
      stops: stopsGoTo(run, thread),
      visits: rowsSay(entries),
      steps: stepsSay(run, thread),
      tasks: run.tasks.map((task) => record.taskSays(run, task)),
      listed: listed(run),
      details: {
        writes: record.detailsFacts(run, false),
        reads: record.detailsFacts(run, true),
      },
    }).toEqual(words.runs.find((one) => one.state === state));
  });
});

describe("the words no recorded run reaches", () => {
  it.each(words.judged)("say what a check gave: $says", ({ criterion, says }) => {
    expect(evidence.baseSays(criterion)).toBe(says);
  });

  it.each(words.locations.at)("tell whether $location is of the task", ({ location, is_of_it }) => {
    expect(evidence.isAbout(location, words.locations.task)).toBe(is_of_it);
  });

  it("tell which files prove each step, and which steps the ones of nobody could prove", () => {
    const { read, steps } = words.proof_files;
    const files = read.plan.steps.map((step) => ({
      step: step.id,
      files: evidence.proofFilesOf(step, read),
    }));
    expect(files).toEqual(steps);
  });

  it("tell what became of the round before", () => {
    for (const { decision, entries, round } of words.rounds) {
      // The recorded words name each step by its title, which is on the card of its plan.
      const card: PlanCard = {
        title: "Plan",
        standing: "proposed",
        blocks: [stepsBlock(decision.plan?.steps ?? [], { kind: "proposed" })],
      };
      const shown = entries.map((entry: ThreadEntry) =>
        entry.body.kind === "plan" ? { ...entry, body: { ...entry.body, card } } : entry,
      );
      expect(evidence.roundBefore(decision, shown)).toEqual(round);
    }
  });

  it("tell what each session used, the dearest first", () => {
    for (const { run, usage } of words.usage) expect(usageSays(run)).toEqual(usage);
  });

  it("tell how each step stands and who did it", () => {
    for (const { run, steps } of words.steps) {
      expect(stepsSay(run, { entries: [], visits: [] })).toEqual(steps);
    }
  });

  it.each(words.receipts)("tell a receipt: $says", ({ standing, says, explains }) => {
    expect(record.receiptSays(standing)).toBe(says);
    expect(record.receiptExplains(standing)).toEqual(explains);
  });

  it.each(words.targets)("tell what a run writes: $writes", ({ target, reads, writes }) => {
    expect(record.readsSay(target)).toBe(reads);
    expect(record.writesSay(target)).toBe(writes);
  });

  it.each(words.events)("tell an event from another of its kind: $says", ({ event, says }) => {
    expect(record.eventSays({ body: event } as Event)).toBe(says);
  });

  it.each(words.failures)("tell in a list what failed: $says", ({ run, says }) => {
    expect(failuresSay(run).map((one) => one.says)).toEqual([says]);
  });

  it.each(words.resumes)("say when a run goes on: $says", ({ at, now, zone, says }) => {
    expect(resumes(at, now, zone)).toBe(says);
  });

  it.each(words.marks)("give $mark the word every screen gives it: $word", ({ mark, word }) => {
    expect(markWord(mark)).toBe(word);
  });

  it("say how what only a screen has stands", () => {
    const states = Object.entries(SCREEN_MARKS).map(([set, marks]) => [
      set,
      Object.fromEntries(
        Object.keys(marks).map((state) => [state, marked(set as StateSet, state as never)]),
      ),
    ]);
    expect(Object.fromEntries(states)).toEqual(words.states);
  });

  it("are the same sentences", () => {
    expect({ ...evidence.SENTENCES, ...record.SENTENCES }).toEqual(words.sentences);
    expect(evidence.HEADINGS).toEqual(words.headings);
    expect(SIGNS).toEqual(words.signs);
  });
});

describe("the code a person reads", () => {
  const reader = codeReaderFromDisk();

  it.each(words.code)("folds as every screen folds it: $name", (one) => {
    if (one.kind === "proof") {
      expect(reader.foldsOfProof(one.path, one.text, one.in_sight)).toEqual(one.folds);
      return;
    }
    const lines = one.kind === "planned" ? reader.plannedLines(one.text) : one.lines;
    if (one.kind === "planned") expect(lines).toEqual(one.lines);
    const changed = lines.flatMap(({ kind }, at) => (kind === "context" ? [] : [at + 1]));
    expect(reader.foldsOfChange(lines.length, changed, one.in_sight)).toEqual(one.folds);
  });
});
