// Who answers in a run. A change of model is a relay, inside one session or from one session to
// the next, and people read both as one conversation.
//
// `conversations` joins the sessions of a run by the link each one has to the one whose work it
// goes on with. `figureOf` says the model a person picked and the one that answers now, `threadOf`
// puts what was said in order with a relay wherever another model comes in, `inARow` gives the part
// of it that one row of the run shows, and `stepAgents` says who runs each seat of a step. No
// screen works any of that out from a session, and none looks for the author of an answer by its
// `seq`, which two sessions of one conversation repeat.
//
// Every other program reads the same in `crates/domain/src/relay.rs` and
// `crates/render/src/relay.rs`. The cases of `crates/testkit/data/relay.json` hold both.

import type {
  KnownCli,
  NodeRouteView,
  ReceiptSession,
  RelayCause,
  SeatView,
  SessionView,
  StandInView,
  TookOverView,
} from "../../protocol/generated";
import { modelWords, providerName, saysDefault } from "./model";

/** What a conversation reads of one of its sessions. */
interface SessionFacts {
  readonly id: string;
  readonly goesOnFrom: string | null;
  readonly node: string;
  readonly task: string | null;
  /** Which reviewer it is. `null` for a step with one session. */
  readonly role: string | null;
  readonly provider: string;
  readonly cli: KnownCli | null;
  /** The ID of the model it was asked to run. */
  readonly model: string;
  readonly name: string;
  readonly effort: string | null;
  readonly tookOver: TookOverView | null;
  readonly standIn: StandInView | null;
  readonly earlier: readonly StandInView[];
}

/** A session as the log of a run or its receipt keeps it. */
type SessionRecord = SessionView | ReceiptSession;

function factsOf(session: SessionRecord): SessionFacts {
  const said = {
    id: session.id,
    goesOnFrom: session.goes_on_from ?? null,
    node: session.node,
    provider: session.provider,
    model: session.model,
    cli: session.cli ?? null,
    name: session.model_name,
    tookOver: session.took_over ?? null,
    standIn: session.stand_in ?? null,
    earlier: session.earlier_stand_ins ?? [],
  };
  return "runner" in session
    ? {
        ...said,
        task: session.accounting?.task ?? null,
        role: session.accounting?.review_role ?? null,
        effort: session.effort ?? null,
      }
    : {
        ...said,
        task: session.task ?? null,
        role: session.role ?? null,
        effort: null,
      };
}

/** One session of a conversation. */
export interface Turn<T> {
  readonly session: T;
  /** The one whose work it goes on with. `null` for the first. */
  readonly before: T | null;
  /**
   * The place in the conversation of the session where the model it was asked to run came in. Two
   * sessions in a row of one model share it.
   */
  readonly modelSince: number;
  /**
   * Whether a person picked that model: the first one, and one that goes on with the work of
   * another that could go on.
   */
  readonly isPick: boolean;
}

/** The sessions that go on with one piece of work, in order. */
export type Conversation<T> = readonly [Turn<T>, ...Turn<T>[]];

export function lastOf<T>(conversation: Conversation<T>): T {
  return (conversation.at(-1) ?? conversation[0]).session;
}

/** `turn` and the ones it goes on from, the nearest first. */
function* backFrom<T>(conversation: Conversation<T>, turn: Turn<T>): Generator<Turn<T>> {
  let at: Turn<T> | undefined = turn;
  while (at) {
    yield at;
    const { before }: Turn<T> = at;
    at = conversation.find(({ session }) => session === before);
  }
}

/**
 * The conversations of `sessions`, in the order their first ones come. Each has its sessions in the
 * order of the list, with every one after the one it goes on from.
 */
export function conversations<T extends SessionRecord>(sessions: readonly T[]): Conversation<T>[] {
  const links = linksOf(sessions.map(factsOf));
  const chains = new Map<number, { at: number; latest: number; depth: number }[]>();
  sessions.forEach((_, at) => {
    const before = [...walk(links, at)];
    const first = before.at(-1) ?? at;
    const link = { at, latest: Math.max(at, ...before), depth: before.length };
    chains.set(first, [...(chains.get(first) ?? []), link]);
  });
  const joined = [...chains].sort(([one], [other]) => one - other);
  return joined.flatMap(([first, chain]) => {
    const session = sessions[first];
    if (!session) return [];
    const turns: [Turn<T>, ...Turn<T>[]] = [...alone(session)];
    const placed = new Map([[first, turns[0]]]);
    const rest = chain.filter(({ at }) => at !== first);
    for (const { at } of rest.sort((a, b) => a.latest - b.latest || a.depth - b.depth)) {
      const next = sessions[at];
      const before = placed.get(links[at] ?? -1);
      if (!next || !before) continue;
      const { modelSince, isPick } = changesModel(factsOf(before.session), factsOf(next))
        ? { modelSince: turns.length, isPick: !next.took_over }
        : before;
      const turn = { session: next, before: before.session, modelSince, isPick };
      placed.set(at, turn);
      turns.push(turn);
    }
    return [turns];
  });
}

/** The conversation of `sessions` that the session `id` is of. */
export function conversationOf<T extends SessionRecord>(
  sessions: readonly T[],
  id: string,
): Conversation<T> | undefined {
  return conversations(sessions).find((turns) => turns.some(({ session }) => session.id === id));
}

/** The conversation of `session` alone, for what says one session. */
export function alone<T extends SessionRecord>(session: T): Conversation<T> {
  return [{ session, before: null, modelSince: 0, isPick: true }];
}

/** The places `at` goes on from, one after the other. */
function* walk(links: readonly (number | null)[], at: number): Generator<number> {
  const seen = new Set<number>();
  let from = links[at] ?? null;
  while (from !== null && !seen.has(from)) {
    seen.add(from);
    yield from;
    from = links[from] ?? null;
  }
}

/**
 * The place of the session each of `sessions` goes on from.
 *
 * A worker sends its own events, so a link can name a session that is not there, one of another
 * step, task or role, or go round in a circle. None of those is a link.
 */
function linksOf(sessions: readonly SessionFacts[]): (number | null)[] {
  const place = new Map<string, number>();
  sessions.forEach(({ id }, at) => {
    if (!place.has(id)) place.set(id, at);
  });
  const links = sessions.map((session) => {
    const from = place.get(session.goesOnFrom ?? "");
    const before = from === undefined ? undefined : sessions[from];
    return from !== undefined && before && areOfOneSeat(session, before) ? from : null;
  });
  return links.map((from, at) => ([...walk(links, at)].includes(at) ? null : from));
}

function areOfOneSeat(one: SessionFacts, other: SessionFacts): boolean {
  return one.node === other.node && one.task === other.task && one.role === other.role;
}

/**
 * Whether `next`, which goes on from `before`, was asked to run another model.
 *
 * Most say what they took over from. One that does not can still run another model, as after a
 * change of the configuration.
 */
function changesModel(before: SessionFacts, next: SessionFacts): boolean {
  const canBeOne = canBe(before, next) || canBe(next, before);
  return next.tookOver !== null || before.provider !== next.provider || !canBeOne;
}

/**
 * Whether the model `one` was asked to run can be the one of `other`: by its name, because the CLI
 * chooses and says which one later, or because it says no version, as `Opus` for `Opus 5.6`.
 */
function canBe(one: SessionFacts, other: SessionFacts): boolean {
  const words = other.name.split(" ");
  const isPartOfIt = one.name.split(" ").every((word) => words.includes(word));
  return (
    one.name === other.name || saysDefault(one.model) || (!/[0-9]/.test(one.model) && isPartOfIt)
  );
}

/** A model as a figure names it. */
interface Named {
  readonly name: string;
  readonly cli: KnownCli | null;
}

/** A model that wrote part of a conversation, or was asked to. */
interface Speaker extends Named {
  readonly effort?: string | null | undefined;
  /** Why it came in, beside it. Absent where nothing asks. */
  readonly label?: string;
}

/**
 * How a model of a figure follows the one before it: it answers now in the place of that one, or
 * it answered part of it.
 */
export type Joint = "then" | "and";

/** One model of a figure. */
export interface Part {
  readonly joint: Joint | null;
  /**
   * Whether the mark of `cli` goes before its name. The first has it, and another one only when
   * its CLI is another.
   */
  readonly marked: boolean;
  readonly cli: KnownCli | null;
  readonly name: string;
  /** The level it runs at, where the figure says it: `high`. */
  readonly effort: string | null;
  /** Whether it does not answer now. */
  readonly muted: boolean;
}

/** Who answers, in the parts a screen draws: `Opus 5.6 → Opus 4.8`, or one model alone. */
export interface Figure {
  readonly parts: readonly [Part, ...Part[]];
  /** Why the last of them came in. `null` for a model that never gave its place. */
  readonly label: string | null;
}

/**
 * The model a person picked first and the one that answers, for a list, a map and plain text. Only
 * a model alone has its level, the one it runs at now.
 */
export function figureOf<T extends SessionRecord>(conversation: Conversation<T>): Figure {
  const pick = asked(factsOf(conversation[0].session));
  const answers = takerOf(conversation);
  if (answers) {
    return { ...levelAlone(change(pick, answers), answers), label: answers.label ?? null };
  }
  const others = othersOf(conversation);
  const named = new Set([pick.name]);
  const rest = others.filter(({ name }) => !named.has(name) && named.add(name));
  const figure: Figure = {
    parts: [part(pick), ...rest.map((other) => joined(pick, other, "and", true))],
    label: others.at(-1)?.label ?? null,
  };
  return levelAlone(figure, factsOf(lastOf(conversation)));
}

/**
 * The same for the head of the conversation, from the last model that a person picked and with the
 * level of the one that answers. That pick stands there alone while it answers: who else did is
 * said below, where it did.
 */
export function headOf<T extends SessionRecord>(conversation: Conversation<T>): Figure {
  const since = conversation.findLast(({ isPick }) => isPick)?.modelSince ?? 0;
  const pick = asked(factsOf((conversation[since] ?? conversation[0]).session));
  const last = conversation.at(-1) ?? conversation[0];
  const facts = factsOf(last.session);
  const own = last.isPick ? null : asked(facts);
  const answers = facts.standIn ? putThere(facts, facts.standIn) : own;
  return answers
    ? withLevel(change(pick, answers), answers)
    : withLevel({ parts: [part(pick)], label: null }, facts);
}

/** The relay to `standIn`, which `cli` put in the place of another of its models. */
export function figureOfStandIn(standIn: StandInView, cli: KnownCli | null): Figure {
  const { from, model_name: to } = standIn;
  return relay({ name: from, cli }, { name: to, cli }, labelOf(standIn));
}

/** The model `words` of `cli` alone, as something says it already with its level. */
export function modelFigure(words: string, cli: KnownCli | null): Figure {
  return { parts: [part({ name: words, cli })], label: null };
}

/** `Opus 5.6 → Opus 4.8`. */
export function figureNames(figure: Figure): string {
  return inWords(figure, signOf);
}

/** `Opus 5.6 then Opus 4.8`, for a reader who does not see the figure. */
export function spokenFigure(figure: Figure): string {
  return inWords(figure, (joint) => joint);
}

/** `words` that have the plain text of a figure in them, for the same reader. */
export function spoken(words: string): string {
  const joints: readonly Joint[] = ["then", "and"];
  return joints.reduce((said, joint) => said.replaceAll(` ${signOf(joint)} `, ` ${joint} `), words);
}

/** The plain text: `Opus 5.6 → Opus 4.8 (flagged request)`. */
export function plainFigure(figure: Figure): string {
  return figure.label === null ? figureNames(figure) : `${figureNames(figure)} (${figure.label})`;
}

export function signOf(joint: Joint): string {
  return joint === "then" ? "→" : "+";
}

function inWords({ parts }: Figure, say: (joint: Joint) => string): string {
  return parts.map((it) => (it.joint ? `${say(it.joint)} ` : "") + modelWords(it)).join(" ");
}

function part({ name, cli }: Named, muted = false): Part {
  return { joint: null, marked: true, cli, name, effort: null, muted };
}

function joined(first: Named, next: Named, joint: Joint, muted: boolean): Part {
  return { ...part(next, muted), joint, marked: next.cli !== first.cli };
}

/** A relay from one model to another, with why in `label`. */
function relay(from: Named, to: Named, label: string): Figure {
  return { ...change(from, to), label };
}

/** `from`, then `to`, or the name once when both have the same one. */
function change(from: Named, to: Named): Figure {
  const parts: Figure["parts"] =
    from.name === to.name ? [part(to)] : [part(from, true), joined(from, to, "then", false)];
  return { parts, label: null };
}

function withLevel({ parts, label }: Figure, { effort = null }: Speaker): Figure {
  const [first, ...rest] = parts;
  const last = rest.pop();
  return {
    label,
    parts: last ? [first, ...rest, { ...last, effort }] : [{ ...first, effort }],
  };
}

function levelAlone(figure: Figure, speaker: Speaker): Figure {
  return figure.parts.length === 1 ? withLevel(figure, speaker) : figure;
}

function asked({ name, effort, cli }: SessionFacts): Speaker {
  return { name, effort, cli };
}

function putThere({ cli }: SessionFacts, standIn: StandInView): Speaker {
  return { name: standIn.model_name, effort: standIn.effort, cli, label: labelOf(standIn) };
}

/** The model that answers now, or answered last, when it is not the one a person picked first. */
function takerOf<T extends SessionRecord>(conversation: Conversation<T>): Speaker | null {
  const last = conversation.at(-1) ?? conversation[0];
  const facts = factsOf(last.session);
  return facts.standIn ? putThere(facts, facts.standIn) : ownTaker(conversation, last);
}

/** The model `turn` was asked to run, when it is not the one a person picked first. */
function ownTaker<T extends SessionRecord>(
  conversation: Conversation<T>,
  { session, modelSince, isPick }: Turn<T>,
): Speaker | null {
  const cameIn = conversation[modelSince];
  const [first, own] = [factsOf(conversation[0].session), factsOf(session)];
  const isBack = isPick && first.provider === own.provider && first.name === own.name;
  if (modelSince === 0 || !cameIn || isBack) return null;
  return { ...asked(own), label: labelOfSession(factsOf(cameIn.session).tookOver, first.name) };
}

/** Everyone but the first pick, in the order they came in, as many times as they did. */
function othersOf<T extends SessionRecord>(conversation: Conversation<T>): Speaker[] {
  return conversation.flatMap((turn, at) => {
    const facts = factsOf(turn.session);
    const own = turn.modelSince === at ? ownTaker(conversation, turn) : null;
    const standIns = facts.standIn ? [...facts.earlier, facts.standIn] : facts.earlier;
    return [...(own ? [own] : []), ...standIns.map((it) => putThere(facts, it))];
  });
}

/** Why a model stopped: beside the two models, and after the name of the one that stopped. */
const CAUSES: Readonly<Record<RelayCause, { label: string; words: string }>> = {
  flagged: { label: "flagged request", words: "does not take requests flagged as unsafe" },
  unavailable: { label: "not available", words: "is not available on this account" },
  overloaded: { label: "overloaded", words: "is overloaded" },
  down: { label: "no answer", words: "did not answer" },
  out_of_quota: { label: "out of quota", words: "ran out of quota" },
  not_allowed: { label: "not allowed", words: "is not allowed by the organization" },
  could_not_start: { label: "could not start", words: "could not start" },
};

/** Why a CLI put another model there, beside it. */
export function labelOf({ because }: { because?: RelayCause | null | undefined }): string {
  return because ? CAUSES[because].label : "no reason given";
}

/**
 * Why a session goes on with another model, beside a figure that begins with `first`. Yunta says
 * what each one took over from, so one that says nothing is there because a person changed the
 * model.
 */
function labelOfSession(tookOver: TookOverView | null | undefined, first: string): string {
  if (!tookOver) return "changed by a person";
  const { from, because } = tookOver;
  const { label } = CAUSES[because];
  // Beside another name alone, it would read as if that one were not allowed.
  return because === "not_allowed" && from !== first ? `${from} ${label}` : label;
}

/** `did not answer`, after the name of the model that stopped. */
export function wordsOf(because: RelayCause): string {
  return CAUSES[because].words;
}

/** Another model comes in here. */
export interface Relay {
  /** The session where it answers. */
  readonly session: string;
  /**
   * How many relays that session had before it. With the session it says which one this is, while
   * more comes in.
   */
  readonly nth: number;
  /** The model that stopped and the one that goes on, with why in its label. */
  readonly figure: Figure;
  /** What happened, in whole sentences. */
  readonly sentence: string;
  /**
   * The runner whose list says who takes over the next time, where that list changes anything. Only
   * for a flagged request that the CLI gave to a model of its own: no list of Yunta comes before a
   * chain that the person wrote in the CLI. Never for a reviewer that must differ from the others,
   * which nobody takes over from.
   */
  readonly listOf: string | null;
}

export interface Author {
  /** `Opus 4.8`. */
  readonly name: string;
  readonly cli: KnownCli | null;
  /** Whether it is the model a person picked. */
  readonly isPick: boolean;
}

/** One entry of a conversation. */
export interface Said<E> {
  readonly entry: E;
  /** Who wrote it, when it is an answer. */
  readonly author: Author | null;
  /**
   * The place in its thread of the relay that its stretch began with. `null` where the model a
   * person picked answers.
   */
  readonly relay: number | null;
}

export type ThreadLine<E> =
  ({ readonly kind: "relay" } & Relay) | ({ readonly kind: "said" } & Said<E>);

/** A conversation as a screen shows it. */
export interface Thread<E> {
  readonly lines: readonly ThreadLine<E>[];
  /**
   * Whether another model than the one a person picked is at work, so the line along its answers
   * has no end yet.
   */
  readonly goesOn: boolean;
}

/** Who wrote an answer: the model its session was asked to run, or one its CLI put there. */
export type Writer = "own" | StandInView;

/** What a thread reads of something that a screen shows of a session. */
export interface Entry {
  readonly session: string;
  readonly seq: number;
  /** `null` for a tool call, a message of the person or a notice, which no model signs. */
  readonly writer: Writer | null;
}

type Step<E> =
  | { readonly takesOver: SessionView; readonly turn: Turn<SessionView> }
  | {
      readonly takesOver?: never;
      readonly turn: Turn<SessionView>;
      /** The entry, or nothing at the end of what the session has. */
      readonly entry?: E;
      /** Who answers there, when that says it. */
      readonly answers: Writer | null;
    };

/**
 * `conversation` with what `entries` has of it, session by session and then by `seq`. The entries
 * of other sessions are left out.
 */
export function threadOf<E extends Entry>(
  conversation: Conversation<SessionView>,
  entries: readonly E[],
): Thread<E> {
  const role = roleOf(conversation);
  const steps = stepsOf(conversation, entries);
  const lines: ThreadLine<E>[] = [];
  const had = new Map<string, number>();
  // Two answers in a row with one key are one stretch.
  const beganAt = new Map<string, number>();
  let now = ownStretch(conversation[0]);
  /** The session of the last thing that says who answers. */
  let heard: string | null = null;
  const begin = (relay: Omit<Relay, "nth">) => {
    const nth = had.get(relay.session) ?? 0;
    had.set(relay.session, nth + 1);
    beganAt.set(now, lines.length);
    lines.push({ kind: "relay", ...relay, nth });
  };
  let isPick = true;
  steps.forEach((step, place) => {
    const { turn } = step;
    if (step.takesOver) {
      now = ownStretch(turn);
      isPick = turn.isPick;
      begin(takeover(role, step.takesOver, turn.session));
      return;
    }
    const { answers, entry } = step;
    if (answers) {
      heard = turn.session.id;
      const before = now;
      now = stretchOf(turn, answers);
      isPick = answers === "own" && turn.isPick;
      if (answers !== "own" && now !== before) {
        const isBack = givesBack(steps.slice(place + 1), now);
        begin(swap(turn.session, leads(conversation, turn), answers, isBack));
      }
    } else if (heard !== turn.session.id) {
      // A session begins on its own model, whoever answered last in the one before.
      now = ownStretch(turn);
      isPick = turn.isPick;
    }
    if (entry) {
      const author = answers ? authorOf(turn, answers) : null;
      const relay = isPick ? null : (beganAt.get(now) ?? null);
      lines.push({ kind: "said", entry, author, relay });
    }
  });
  return { lines, goesOn: lastOf(conversation).active && !isPick };
}

/**
 * How far the line along a stretch goes beside one thing of it: `through` while more of the
 * stretch follows or another model comes in, `ends` at the last thing of it, and `goes_on` at the
 * last thing so far of a model at work.
 */
export type Along = "through" | "ends" | "goes_on";

/** A line of a thread among the ones a screen shows, with how far the line of its stretch goes. */
export type Shown<E> =
  | ({ readonly kind: "relay"; readonly along: Along } & Relay)
  | {
      readonly kind: "said";
      readonly entry: E;
      readonly author: Author | null;
      /** `null` for what is of no stretch. */
      readonly along: Along | null;
    };

/**
 * What a row shows of `conversation`, where the row has the sessions that `has` says and `entries`
 * is what they said. Where the first of it is of a stretch that began in an earlier row, the relay
 * of that stretch comes first.
 */
export function inARow<E extends Entry>(
  conversation: Conversation<SessionView>,
  entries: readonly E[],
  has: (session: string) => boolean,
): Shown<E>[] {
  const { lines, goesOn } = threadOf(conversation, entries);
  const first = lines.find((line) => line.kind === "said");
  const began = first?.kind === "said" ? first.relay : null;
  const shown = lines.filter(
    (line, place) => line.kind === "said" || has(line.session) || place === began,
  );
  const last: Along = goesOn && has(lastOf(conversation).id) ? "goes_on" : "ends";
  return shown.map((line, place) => {
    const next = shown[place + 1];
    const follows = next?.kind === "relay" || (next !== undefined && next.relay !== null);
    const along = follows ? "through" : next ? "ends" : last;
    if (line.kind === "relay") return { ...line, along };
    const { entry, author, relay } = line;
    return { kind: "said", entry, author, along: relay === null ? null : along };
  });
}

function stepsOf<E extends Entry>(
  conversation: Conversation<SessionView>,
  entries: readonly E[],
): Step<E>[] {
  const steps = conversation.flatMap((turn, place): Step<E>[] => {
    const { session, before, modelSince } = turn;
    const own = entries.filter((entry) => entry.session === session.id);
    const said = own
      .sort((a, b) => a.seq - b.seq)
      .map((entry) => ({ turn, entry, answers: entry.writer }));
    const last = said.findLast(({ answers }) => answers !== null)?.answers ?? null;
    return [
      ...(before && modelSince === place ? [{ takesOver: before, turn }] : []),
      ...said,
      // The model it runs now may have answered nothing yet.
      { turn, answers: runsNow(session, last) },
    ];
  });
  // A reason stands for the whole stretch, wherever in it the CLI said it.
  return withReasons(withReasons(steps).reverse()).reverse();
}

/** `steps` where each answer with no reason has the one that came before it in its stretch. */
function withReasons<E>(steps: readonly Step<E>[]): Step<E>[] {
  let last: StandInView | null = null;
  return steps.map((step) => {
    const answers = step.takesOver ? "own" : step.answers;
    if (answers === null) return step;
    if (answers === "own") {
      last = null;
      return step;
    }
    const isSame = last?.model_name === answers.model_name && last.from === answers.from;
    if (isSame && !answers.because) return { ...step, answers: last };
    last = answers;
    return step;
  });
}

/** The model that `session` runs, where `last` wrote its last answer. */
function runsNow({ stand_in, earlier_stand_ins = [] }: SessionView, last: Writer | null): Writer {
  if (stand_in) return stand_in;
  // An answer reaches a screen before the session that says who came in.
  const isNews =
    last !== null &&
    last !== "own" &&
    !earlier_stand_ins.some(({ model_name }) => model_name === last.model_name);
  return isNews ? last : "own";
}

function ownStretch({ modelSince }: Turn<SessionView>): string {
  return `own ${modelSince}`;
}

function stretchOf(turn: Turn<SessionView>, writer: Writer): string {
  if (writer === "own") return ownStretch(turn);
  return JSON.stringify([writer.model_name, writer.from, writer.because ?? null]);
}

/** Whether `stretch`, which `after` goes on with, ends where the session's own model is back. */
function givesBack<E>(after: readonly Step<E>[], stretch: string): boolean {
  const end = after.find(
    (step) => step.takesOver || (step.answers && stretchOf(step.turn, step.answers) !== stretch),
  );
  return end !== undefined && !end.takesOver && end.answers === "own";
}

function authorOf({ session, isPick }: Turn<SessionView>, writer: Writer): Author {
  const cli = session.cli ?? null;
  return writer === "own"
    ? { name: session.model_name, cli, isPick }
    : { name: writer.model_name, cli, isPick: false };
}

/**
 * The runner whose list says who takes over from the session of `turn`: the one its step names, or
 * the one a person has named since. One that took over does so in the place of that runner, and a
 * session after a restart is where the one before it was.
 */
function leads(conversation: Conversation<SessionView>, turn: Turn<SessionView>): string {
  for (const { session, before } of backFrom(conversation, turn)) {
    if (!session.took_over && before?.runner !== session.runner) return session.runner;
  }
  return conversation[0].session.runner;
}

/** The CLI of `session`, which `runner` leads, went on with `standIn`. */
function swap(
  session: SessionView,
  runner: string,
  standIn: StandInView,
  isBack: boolean,
): Omit<Relay, "nth"> {
  const { model_name: to, from, because } = standIn;
  const chose = cliName(session);
  return {
    session: session.id,
    figure: figureOfStandIn(standIn, session.cli ?? null),
    sentence: because
      ? `${from} ${wordsOf(because)}. ${chose} chose ${to}${isBack ? " for this one" : ""}.`
      : `${chose} answered with ${to} in place of ${from} and gave no reason.`,
    listOf: because === "flagged" && !session.distinct ? runner : null,
  };
}

/** `next` goes on with the work of `before` on another model. */
function takeover(role: string, before: SessionView, next: SessionView): Omit<Relay, "nth"> {
  const { took_over, model_name: to } = next;
  const answered = before.stand_in?.model_name ?? before.model_name;
  // A CLI can try to move to a model that the organization does not allow, which does nothing.
  const wasCut = took_over?.because === "not_allowed" && took_over.from !== answered;
  const from = took_over && !wasCut ? took_over.from : answered;
  const on = from === to ? ` on ${cliName(next)}` : "";
  let why = "A person changed the model.";
  if (took_over) {
    const words = wordsOf(took_over.because);
    why = wasCut
      ? `${cliName(before)} tried to move to ${took_over.from}, which ${words}.`
      : `${from} ${words}.`;
  }
  return {
    session: next.id,
    figure: relay(
      { name: from, cli: before.cli ?? null },
      { name: to, cli: next.cli ?? null },
      labelOfSession(took_over, from),
    ),
    sentence: `${why} ${role} goes on with ${to}${on}, which gets the files as they are and a summary.`,
    listOf: null,
  };
}

/** What people call the CLI of `session`. */
export function cliName({ provider, cli }: Pick<SessionView, "provider" | "cli">): string {
  return providerName(provider, cli ?? null);
}

/**
 * The role that `conversation` is of: which reviewer it is, or the runner its step names. A session
 * that took over can run another runner, and is still of that role.
 */
export function roleOf(conversation: Conversation<SessionView>): string {
  const { accounting, runner } = conversation[0].session;
  return accounting?.review_role ?? runner;
}

/** `builder · implement · visit 1`, which a conversation keeps whoever takes over. */
export function nameOf(conversation: Conversation<SessionView>): string {
  const { node, visit } = conversation[0].session;
  return `${roleOf(conversation)} · ${node} · visit ${visit}`;
}

/** Who works in a step. */
export interface StepAgent {
  /** Which reviewer it is, or which task it is at. `null` where the whole step reads the same. */
  readonly role: string | null;
  readonly figure: Figure;
}

/**
 * Who runs the step `node` of a run with `sessions`: the conversations that are of this visit, or
 * what a seat starts with until one is. Reviewers are told apart always, and tasks once they do
 * not read the same.
 *
 * A conversation can begin on an earlier visit: the answer to a question and a restart of the
 * daemon each open a visit of their own. A reviewer whose review of an earlier visit stays opens
 * none in this one, so it is who made that review.
 */
export function stepAgents(
  sessions: readonly SessionView[],
  {
    path,
    visits,
    status,
    seats = [],
    review_roles = {},
  }: Pick<NodeRouteView, "path" | "visits" | "status" | "seats" | "review_roles">,
): StepAgent[] {
  const ofTheStep = conversations(sessions).filter((it) => lastOf(it).node === path);
  const isOfThisVisit = (it: Conversation<SessionView>) => lastOf(it).visit === visits;
  const starts = ({ model, cli }: SeatView) => modelFigure(model, cli ?? null);
  if (seats.length > 1) {
    return seats.map((seat) => {
      const opensNoMore = status === "finished" || review_roles[seat.role] != null;
      // One that had to start again works in the last of its conversations.
      const own = ofTheStep.findLast(
        (it) => roleOf(it) === seat.role && (opensNoMore || isOfThisVisit(it)),
      );
      return { role: seat.role, figure: own ? figureOf(own) : starts(seat) };
    });
  }
  const ran = ofTheStep.filter(isOfThisVisit);
  const figures = ran.map(figureOf);
  const [first] = figures;
  if (!first) return seats.map((seat) => ({ role: null, figure: starts(seat) }));
  if (new Set(figures.map((figure) => JSON.stringify(figure))).size === 1) {
    return [{ role: null, figure: first }];
  }
  return ran.map((it) => ({
    role: it[0].session.accounting?.task ?? roleOf(it),
    figure: figureOf(it),
  }));
}
