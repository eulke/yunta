import { describe, expect, it } from "vitest";
import casesJson from "../../../../crates/testkit/data/relay.json";
import type {
  AgentProfileIcon,
  Distinct,
  KnownCli,
  RelayCause,
  SeatView,
  SessionView,
  StandInView,
  StepStanding,
} from "../../protocol/generated";
import { modelWords } from "./model";
import {
  type Along,
  conversations,
  type Figure,
  figureNames,
  figureOf,
  inARow,
  labelOf,
  plainFigure,
  spokenFigure,
  stepAgents,
  threadOf,
  wordsOf,
} from "./relay";

/** What a case says of a session. The rest is the same for all. */
interface SaidOfSession {
  id: number;
  goes_on_from?: number;
  node?: string;
  visit?: number;
  agent_profile?: string;
  icon?: AgentProfileIcon;
  task?: string;
  review_role?: string;
  distinct?: Distinct;
  provider?: string;
  cli?: KnownCli | null;
  model?: string;
  model_name?: string;
  is_over?: boolean;
}
interface Heard {
  session: number;
  seq: number;
  stand_in?: StandInView;
}
interface Cases {
  causes: Record<RelayCause, [label: string, words: string]>;
  conversations: { case: string; sessions: SaidOfSession[]; entries: Heard[]; reads: unknown[] }[];
  links: { case: string; sessions: SaidOfSession[]; conversations: number[][] }[];
  /**
   * What a row that has the sessions `row` shows of the conversation of `sessions`: each relay by
   * its models and its number, and each thing said by its place, with how far the line goes beside
   * it.
   */
  rows: {
    case: string;
    sessions: SaidOfSession[];
    entries: Heard[];
    row: number[];
    shows: string[];
  }[];
  steps: {
    case: string;
    visits: number;
    standing?: StepStanding | null;
    review_roles?: Record<string, number | null>;
    seats: (Pick<SeatView, "role" | "model"> & Partial<SeatView>)[];
    sessions: SaidOfSession[];
    agents: {
      role?: string;
      agent_profile: string | null;
      icon?: AgentProfileIcon;
      figure: string;
    }[];
  }[];
}
const cases = casesJson as unknown as Cases;

function sessionOf({ id, goes_on_from, is_over, task, review_role, ...said }: SaidOfSession) {
  const provider = said.provider ?? "claude";
  const model_name = said.model_name ?? "Opus 5.6";
  return {
    node: "build",
    visit: 1,
    agent_profile: "builder",
    provider,
    cli: provider as KnownCli,
    model_name,
    model: model_name,
    ...said,
    id: String(id),
    goes_on_from: goes_on_from?.toString(),
    active: !is_over,
    accounting: { task, review_role },
  } as SessionView;
}

function entriesOf(heard: readonly Heard[]) {
  return heard.map(({ session, seq, stand_in: writer = "own" as const }, at) => ({
    at,
    session: String(session),
    seq,
    writer,
  }));
}

const ALONG: Record<Along, string> = { through: " ┆", ends: " ┴", goes_on: " …" };

function partsOf({ parts }: Figure): string[] {
  return parts.map((part) => {
    const joint = part.joint ? `${part.joint} ` : "";
    const mark = part.marked ? `[${part.cli ?? "unknown"}] ` : "";
    return `${joint}${mark}${modelWords(part)}${part.muted ? " (muted)" : ""}`;
  });
}

// Reached by: `crates/testkit/data/relay.json`, `crates/render/src/relay.rs`,
// `crates/domain/src/relay.rs`
describe("who answers in a run", () => {
  it("keeps the profile of each answer through a fallback, a CLI swap and a rebind", () => {
    const standIn = { from: "Opus 5.6", model_name: "Opus 4.8", because: "flagged" } as const;
    const sessions: SessionView[] = [
      sessionOf({ id: 1, agent_profile: "builder", icon: "cat" }),
      {
        ...sessionOf({ id: 2, goes_on_from: 1, agent_profile: "reserve", icon: "owl" }),
        took_over: { from: "Opus 5.6", because: "down" },
        stand_in: standIn,
      },
      sessionOf({ id: 3, goes_on_from: 2, agent_profile: "reserve", icon: "fox" }),
    ];
    const [conversation] = conversations(sessions);
    if (!conversation) throw new Error("the sessions share a conversation");
    const entries = entriesOf([
      { session: 3, seq: 1 },
      { session: 1, seq: 1 },
      { session: 2, seq: 1, stand_in: standIn },
    ]);
    const { lines } = threadOf(conversation, entries);
    expect(lines).toMatchObject([
      { kind: "said", author: { name: "Opus 5.6", agent_profile: "builder", icon: "cat" } },
      { kind: "relay", agent_profile: "reserve", icon: "owl" },
      { kind: "relay", agent_profile: "reserve", icon: "owl", listOf: "builder" },
      { kind: "said", author: { name: "Opus 4.8", agent_profile: "reserve", icon: "owl" } },
      { kind: "said", author: { name: "Opus 5.6", agent_profile: "reserve", icon: "fox" } },
    ]);
  });

  it.each(cases.conversations)("a conversation: $case", ({ sessions, entries: heard, reads }) => {
    const entries = entriesOf(heard);
    const read = conversations(sessions.map(sessionOf)).map((conversation) => {
      const figure = figureOf(conversation);
      const { lines, goesOn } = threadOf(conversation, entries);
      return {
        sessions: conversation.map(({ session }) => Number(session.id)),
        plain: plainFigure(figure),
        spoken: spokenFigure(figure),
        parts: partsOf(figure),
        thread: lines.map((line) => {
          if (line.kind === "relay") {
            return {
              session: Number(line.session),
              figure: plainFigure(line.figure),
              sentence: line.sentence,
              list_of: line.listOf,
            };
          }
          const { entry, author, relay } = line;
          const along = relay === null ? "" : " ┆";
          return `${entry.at}${along} ${author.name}${author.isPick ? " (pick)" : ""}`;
        }),
        goes_on: goesOn,
      };
    });
    expect(read).toEqual(reads);
  });

  it.each(cases.links)("a link: $case", ({ sessions, conversations: joined }) => {
    const read = conversations(sessions.map(sessionOf));
    expect(read.map((turns) => turns.map(({ session }) => Number(session.id)))).toEqual(joined);
  });

  it.each(cases.rows)("a row: $case", ({ sessions, entries, row, shows }) => {
    const [conversation, ...others] = conversations(sessions.map(sessionOf));
    if (!conversation) throw new Error("a row is of a conversation");
    expect(others).toEqual([]);
    const shown = inARow(conversation, entriesOf(entries), (id) => row.includes(Number(id)));
    const words = shown.map((line) => {
      const said =
        line.kind === "relay" ? `${figureNames(line.figure)} #${line.nth}` : line.entry.at;
      return `${said}${line.along === null ? "" : ALONG[line.along]}`;
    });
    expect(words).toEqual(shows);
  });

  it("says each cause in one label and one sentence", () => {
    const causes = Object.entries(cases.causes) as [RelayCause, [string, string]][];
    for (const [because, said] of causes) {
      expect([labelOf({ because }), wordsOf(because)]).toEqual(said);
    }
  });

  it.each(cases.steps)("a step: $case", ({ sessions, agents, ...step }) => {
    const reviews = Object.entries(step.review_roles ?? {});
    const node = {
      path: "build",
      visits: step.visits,
      seats: step.seats.map((seat) => ({ agent_profile: seat.role, picked: false, ...seat })),
      standing: step.standing ?? ({ kind: "running" } as const),
      review_roles: Object.fromEntries(
        reviews.map(([role, session]) => [role, session === null ? null : String(session)]),
      ),
    };
    const read = stepAgents(sessions.map(sessionOf), node).map(
      ({ role, agent_profile, icon, figure }) => ({
        ...(role === null ? {} : { role }),
        agent_profile,
        ...(icon === null ? {} : { icon }),
        figure: plainFigure(figure),
      }),
    );
    expect(read).toEqual(agents);
  });
});
