// The script of a run's window, `crates/testkit/data/run_window_script.json`, read for the suites
// that run it: one run at the moments it goes through, and the cases every screen runs.
// `yunta_testkit::run_window` reads the same file for the Rust suites and says what each step means
// and what a driver answers by itself.
//
// Not a fake daemon: nothing here judges a value. Each moment is one the engine leaves a run at, in
// the engine's own words.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type {
  Addressee,
  CapKind,
  DecisionView,
  ErrorCode,
  ExactModel,
  GrantProposalView,
  MeterLevel,
  ModelPick,
  NoteDestination,
  Outlook,
  OutsidePlan,
  Part,
  PartNote,
  Passage,
  ProviderModelsView,
  ProviderQuotasView,
  Role,
  RunThread,
  RunView,
  SideChat,
  ThreadEntry,
  Visited,
  VoiceMessage,
  WrittenAmount,
} from "../../protocol/generated";
import type { Along } from "../models/relay";
import type { Asks, Focus, Link } from "./runWindow";
import { withCards } from "./runWindowPlan";

export interface ScriptPlace {
  part: Part;
  passage?: Passage;
  document?: string;
  removed?: boolean;
  words: string;
}

/** Everything a `decision.resolve` carries. A field a step leaves out is one it does not hold. */
export interface SentAnswer {
  decision: string;
  option: string;
  text?: string;
  notes?: PartNote[];
  answers?: Record<string, unknown>;
  model?: ModelPick;
  outside_plan?: OutsidePlan;
  revision: number;
}

export interface ShownHeader {
  title?: string;
  standing?: string;
  calm?: string;
  menu?: string[];
  lines?: string[];
}

/** What a meter says, and how close it is to its limit. */
export interface ShownMeter {
  /** `$22.31 of $25`. */
  amount: string;
  level: MeterLevel;
  /** What reads beside it with less weight. */
  aside?: string;
  left?: string;
  /** What who hears it hears. */
  reader?: string;
}

/** What one model used. */
export interface ShownModelUse {
  /** `Claude Code`. */
  provider: string;
  model: string;
  used: string;
  in_progress?: string;
}

/** A window of a plan a person has. */
export interface ShownPlan {
  provider: string;
  name: string;
  used: string;
  level: MeterLevel;
  resets_at?: number;
}

export interface ShownUsageCard {
  meter?: ShownMeter;
  /** `Spent $16.75`, in the order they stand. */
  parts?: string[];
  models?: ShownModelUse[];
  plans?: ShownPlan[];
  who_pays?: string;
  /** It has the button `Raise the limit`. */
  raises_the_limit?: boolean;
}

/** Where a grant leaves the limit it raises. An empty `line` states that nobody said it. */
export interface ShownNewLimit {
  /** `New limit $32, $5.55 left`. */
  line: string;
  /** What the meter would read. */
  amount?: string;
  /** The mark of the limit before it, in the unit of the bar. */
  was?: number;
}

/** The notice that the rest of the plan may not fit. An empty `line` states that there is none. */
export interface ShownPlanFit {
  title?: string;
  line: string;
  /** What the meter under it reads. */
  amount?: string;
  /** How long the part that is an estimate is, in the unit of the bar. */
  expected?: number;
}

export interface ShownButton {
  label: string;
  to?: string;
  main?: boolean;
  recommended?: boolean;
  off?: string;
  /** What the control before it reads, which picks the model it goes on with. */
  model?: string;
}

/** What the words that go with an answer would do. */
interface WordsGo {
  /** Where each option would take them. */
  by_option?: Record<string, NoteDestination[]>;
  /** What they would do as the amount of a grant. */
  amount?: WrittenAmount;
}

/** One way for the run to go on after the yes to a plan. */
export interface ShownLeeway {
  name: string;
  says: string;
  picked?: boolean;
  /** Why nobody can pick it. */
  blocked?: string;
}

export interface ShownNote {
  place: string;
  words: string;
  says?: string;
  editable?: boolean;
}

export interface ShownBox {
  asks?: Asks;
  to?: string;
  /** The ones it shows: none when what it asks already says whom the answer is for. */
  recipients?: string[];
  done?: string[];
  heading?: string;
  /** How far the run goes by itself after the yes, the whole line. */
  leeway?: string;
  /** The ways it can go, while they show. */
  leeway_options?: ShownLeeway[];
  details?: string[];
  unchecked_inputs?: Record<string, string>;
  which?: string;
  amount?: string;
  /** The ones a person can tap, and which of them the field holds. */
  amounts?: string[];
  chosen?: string;
  new_limit?: ShownNewLimit;
  may_not_fit?: ShownPlanFit;
  notes?: ShownNote[];
  quote?: string;
  text?: string;
  placeholder?: string;
  note?: string;
  /** In the order they stand. */
  buttons?: ShownButton[];
  why_off?: string[];
  off?: string;
}

export interface ShownGoing {
  place: string;
  words: string;
  goes: string;
  warning?: string;
}

export interface ShownLimit {
  cap: CapKind;
  /** The names of the limits it can raise. One left out may read anything. */
  caps?: string[];
  amount: string;
  amounts?: string[];
  chosen?: string;
  new_limit?: ShownNewLimit;
  placeholder: string;
  nodes: string[];
}

export interface ShownConfirmation {
  title?: string;
  lines?: string[];
  unchecked_inputs?: Record<string, string>;
  answers?: string[];
  notes?: ShownGoing[];
  unopened?: string[];
  accepted?: boolean;
  new_limit?: ShownNewLimit;
  limit?: ShownLimit;
  signs?: string;
  confirm?: string;
  blocked?: string;
  reads_again?: boolean;
  refused?: string;
}

export interface ShownQuestion {
  text: string;
  answer: string;
  says: string;
}

/** A row of the thread for an open decision that is not in the box. */
export interface ShownWaiting {
  question: string;
  detail?: string;
  caution?: string;
  /** It has the button that brings it to the box. It does when a step leaves it out. */
  answerable?: boolean;
}

export interface ShownMessage {
  text: string;
  says: string;
  sends_again?: boolean;
}

export interface ShownCall {
  about: string;
  status: string;
  took?: string;
}

/** `along` says how far the line of a model that took over goes beside it. */
export type ShownSaid =
  /** Another model comes in. `choose` is the runner whose list says who does the next time. */
  | {
      kind: "relay";
      models: string;
      label: string;
      sentence: string;
      choose?: string;
      along: Along;
    }
  /** `by` is who wrote it, when it is not the model a person picked. */
  | { kind: "prose"; text: string; by?: string; along?: Along }
  | { kind: "tools"; summary: string; folded: boolean; calls: ShownCall[]; along?: Along }
  | { kind: "output"; text: string; along?: Along };

export type ShownChatRow =
  | { kind: "moment"; words: string }
  | {
      kind: "exchange";
      question: string;
      about?: string;
      reading?: string;
      /** The relay to the model that wrote it, when it is not the one that answers the chat. */
      by?: string;
      answer?: string;
      draft?: string;
      used?: string;
      problem?: string;
      offers: string[];
    };

/** Who answers, and what it used. */
export interface ShownChatCost {
  /** Empty when nobody does, and then nothing stands there. */
  answered_by: string;
  /** `$0.02 of $1 today`. */
  amount?: string;
  /** Clear when a step leaves it out. */
  level?: MeterLevel;
}

export interface ShownChatBox {
  about?: string;
  text?: string;
  suggestions?: string[];
  off?: string;
  /** `Ask` can be pressed. */
  can_ask?: boolean;
  cost?: ShownChatCost;
}

export type ShownOpens =
  "runs" | "usage" | { run: { id: string; warnings?: string[] } } | { new_run: string };

export type Step =
  // What the person does.
  /** The run is one they started just now. It goes before `open`. */
  | { step: "began_with"; warnings: string[] }
  | { step: "open" }
  | { step: "leave" }
  | { step: "go_to"; decision: string }
  | { step: "write_to"; to: string }
  | { step: "write"; text: string }
  | ({ step: "quote" } & ScriptPlace)
  /** What the button that takes the place to the box reads. Empty where there is none. */
  | ({ step: "quote_offers"; says: string } & ScriptPlace)
  | { step: "drop_quote" }
  | { step: "keep_note" }
  | { step: "open_note"; place: string; words: string }
  | { step: "remove_note"; place: string; words: string }
  | { step: "answer_question"; decision: string; question: string; answer?: string | null }
  | { step: "set_amount"; amount: string }
  | { step: "show_leeway"; open: boolean }
  | { step: "pick_leeway"; option: string }
  /** Taps the amount that reads `amount`. */
  | { step: "tap_amount"; amount: string }
  | { step: "press"; button: string }
  | { step: "pick"; item: string }
  | { step: "open_models" }
  | { step: "pick_model"; provider: string; model: string }
  | { step: "close_models" }
  | { step: "resume_from_checkpoint" }
  /** Opens the card of the header's meter. */
  | { step: "open_usage" }
  | { step: "close_usage" }
  | { step: "raise_the_limit" }
  | { step: "open_usage_in_the_record" }
  | { step: "set_limit"; cap: CapKind; node?: string | null }
  | { step: "accept"; on: boolean }
  | { step: "confirm" }
  | { step: "back" }
  | { step: "read_again" }
  | { step: "send_again"; text: string }
  | { step: "take_back"; text: string }
  | { step: "open_place"; part: Part }
  | { step: "open_row"; session: string }
  | { step: "close_row"; session: string }
  | { step: "read_further_back"; session: string }
  | { step: "open_chat" }
  | { step: "close_chat" }
  | { step: "write_in_chat"; text: string }
  | ({ step: "ask_about" } & ScriptPlace)
  | { step: "ask" }
  | { step: "suggest"; question: string }
  | { step: "stop_chat" }
  | { step: "ask_again"; question: string }
  | { step: "use_draft"; question: string }
  | { step: "wait"; ms: number }
  // What the daemon answers.
  | { step: "run_moves"; to: string }
  | { step: "late_answer"; of: string }
  | { step: "hold_reads" }
  | { step: "answer_reads"; as_at?: string }
  | { step: "fail_reads"; fix: string }
  | { step: "link"; state: Link["kind"]; reason?: string }
  | ({ step: "words_would_go" } & WordsGo)
  /** Answers a `run.grant_preview` with `preview`. */
  | { step: "grant_would_do"; preview: string }
  | { step: "accept_message" }
  | { step: "note_kept"; to: string }
  | { step: "refuse"; code: ErrorCode; fix: string }
  | {
      step: "answered";
      to: string;
      granted?: string;
      picked?: ExactModel;
      warnings?: string[];
    }
  /** The answer to a stop, a close or a sync. */
  | { step: "acted"; to: string }
  | { step: "resumed"; to: string; model?: ExactModel; warnings?: string[] }
  | { step: "granted"; to: string; granted: string }
  | { step: "interrupted" }
  | { step: "deleted" }
  | { step: "started"; run: string; warnings?: string[] }
  | { step: "keeps"; session: string; voice: string }
  | { step: "hears"; frames: VoiceMessage[] }
  | { step: "lags" }
  | { step: "chat_is"; chat: string }
  | { step: "chat_refuses"; code: ErrorCode; fix: string }
  // What the screen sent and shows.
  | { step: "reads_sent"; methods: string[] }
  | { step: "words_read"; text?: string; notes?: PartNote[] }
  /** A `run.grant_preview`, with the amount as the person wrote it. */
  | { step: "grant_read"; cap: CapKind; node?: string; text?: string }
  /** `again` when it goes with the key it went with before. */
  | { step: "message_sent"; session: string; text: string; again?: boolean }
  | { step: "note_sent"; part: Part; passage?: Passage; text: string }
  | ({ step: "answer_sent" } & SentAnswer)
  | { step: "interrupt_sent"; session: string; text?: string | null }
  | { step: "act_sent"; method: string; model?: ModelPick; force?: boolean }
  | { step: "grant_sent"; cap: CapKind; amount: string; node?: string | null }
  | { step: "start_sent"; request: string; again?: boolean }
  | { step: "question_sent"; question: string; about?: string }
  | { step: "stop_chat_sent" }
  | { step: "nothing_sent" }
  | { step: "chat_waits"; waits: boolean }
  | { step: "marked_opened"; places: string[] }
  | ({ step: "header_shows" } & ShownHeader)
  | ({ step: "meter_shows" } & ShownMeter)
  | { step: "no_meter" }
  | ({ step: "usage_card_shows" } & ShownUsageCard)
  | { step: "no_usage_card" }
  /** With `level`, it is what the agent of the step used of a limit of its own. */
  | { step: "step_amount"; entry: string; says: string; level?: MeterLevel }
  | ({ step: "box_shows" } & ShownBox)
  | { step: "models_open"; open: boolean }
  | { step: "no_box"; words: string }
  | ({ step: "confirmation_shows" } & ShownConfirmation)
  | { step: "waiting_shows"; decisions: ShownWaiting[] }
  | { step: "questions_show"; decision: string; answered: string; rows: ShownQuestion[] }
  | { step: "outgoing_shows"; messages: ShownMessage[] }
  | { step: "thread_starts_at"; entry: string }
  | { step: "entry_says"; entry: string; lines: string[] }
  | { step: "session_says"; session: string; said: ShownSaid[]; further_back?: boolean }
  | { step: "live_line_says"; session: string; does: string; beat: string }
  | { step: "chat_shows"; rows: ShownChatRow[] }
  | ({ step: "chat_box_shows" } & ShownChatBox)
  | { step: "focus_on"; at: Focus }
  | { step: "screen_opens"; opens: ShownOpens };

export interface ScriptCase {
  name: string;
  /** The rule it proves, in a sentence. */
  rule: string;
  /** Where the run is when the window opens. */
  at: string;
  /** What the reader is to the daemon. An approver when a case does not say. */
  role?: Role;
  steps: Step[];
}

export interface VoicePage {
  items: VoiceMessage[];
  next_cursor?: string | null;
}

interface Script {
  /** The clock when a case starts. */
  now: number;
  /** What `run.get` answers, but for what a moment says otherwise. */
  run: RunView;
  /** What `provider.models` answers, but for the account a moment says ran out. */
  models: ProviderModelsView[];
  /** What `provider.quotas` answers. */
  quotas: ProviderQuotasView;
  entries: Record<string, ThreadEntry>;
  visits: Record<string, Visited>;
  addressees: Record<string, Addressee>;
  /** What `decision.get` answers, but for the revision it is read at, which a moment says. */
  decisions: Record<string, Omit<DecisionView, "revision">>;
  moments: Record<
    string,
    {
      run: Partial<RunView>;
      outlook: Outlook;
      says: string;
      entries: string[];
      visits?: string[];
      addressees: string[];
      decisions?: string[];
      /** The provider whose account has no quota left. */
      out_of_quota?: string;
    }
  >;
  /** What `run.voice` answers. A page is read further back at the page its cursor names. */
  voices: Record<string, VoicePage>;
  /** What the side chat is. The one called `empty` is what a case starts with. */
  chats: Record<string, SideChat>;
  /** What `run.grant_preview` answers. */
  previews: Record<string, GrantProposalView>;
  cases: ScriptCase[];
}

export const SCRIPT = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../crates/testkit/data/run_window_script.json",
    ),
    "utf8",
  ),
) as Script;

/** The run at one moment, as the daemon answers it. */
export interface Moment {
  run: RunView;
  thread: RunThread;
  decisions: DecisionView[];
  models: ProviderModelsView[];
}

/**
 * What a screen sent to an agent, as the daemon keeps it: a thread gives each message its key back,
 * to nobody but who sent it.
 */
export class SentWords {
  /** A message is recorded later than the revision of the run it was sent at. */
  private readonly sent: { words: string; key: string; at: number }[] = [];

  /** `words` went with `key` while the run was at `moment`. Whether it went before. */
  went(words: string, key: string, moment: Moment): boolean {
    const again = this.sent.some((one) => one.key === key);
    this.sent.push({ words, key, at: moment.run.revision });
    return again;
  }

  /** The thread of `moment` with the keys of the messages that came from here. */
  thread({ thread }: Moment): RunThread {
    const told = structuredClone(thread);
    for (const { id, body } of told.entries) {
      if (body.kind !== "message") continue;
      const recorded = Number(id.replace("message:", ""));
      const key = this.sent.find((one) => one.words === body.text && one.at < recorded)?.key;
      if (key !== undefined) body.idempotency_key = key;
    }
    return told;
  }
}

export function decisionAt({ decisions }: Pick<Moment, "decisions">, decision: string) {
  const held = decisions.find(({ id }) => id === decision);
  if (!held) throw new Error(`\`${decision}\` is not open`);
  return structuredClone(held);
}

/**
 * What the daemon answers when it is asked about `decision` with words that would do `words`.
 */
export function readWithWords(
  { decisions }: Moment,
  decision: string,
  { by_option = {}, amount }: WordsGo,
): DecisionView {
  const view = decisionAt({ decisions }, decision);
  for (const [option, routes] of Object.entries(by_option)) {
    const entry = view.menu.find((offered) => offered.option === option);
    if (!entry) throw new Error(`the menu has no \`${option}\``);
    entry.note_routing = routes;
  }
  if (amount) {
    const grant = view.menu.find((entry) => entry.grant)?.grant;
    if (!grant) throw new Error("no option grants anything");
    grant.written = amount;
  }
  return view;
}

/** What the script calls `name`, a copy of its own: no case changes what another one reads. */
export function named<T>(all: Record<string, T>, name: string): T {
  const held = all[name];
  if (held === undefined) {
    throw new Error(`the script has no \`${name}\``);
  }
  return structuredClone(held);
}

export function momentCalled(name: string): Moment {
  const moment = named(SCRIPT.moments, name);
  const run = { ...structuredClone(SCRIPT.run), ...moment.run };
  return {
    run,
    thread: {
      run: run.id,
      revision: run.revision,
      outlook: moment.outlook,
      moment: moment.says,
      entries: withCards(moment.entries.map((entry) => named(SCRIPT.entries, entry))),
      visits: (moment.visits ?? []).map((visited) => named(SCRIPT.visits, visited)),
      addressees: moment.addressees.map((to) => named(SCRIPT.addressees, to)),
    },
    decisions: (moment.decisions ?? []).map((decision) => ({
      ...named(SCRIPT.decisions, decision),
      revision: run.revision,
    })),
    models: structuredClone(SCRIPT.models).map((list) =>
      list.provider === moment.out_of_quota ? { ...list, out_of_quota_at: SCRIPT.now } : list,
    ),
  };
}
