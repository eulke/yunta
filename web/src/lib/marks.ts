// How a thing stands: one mark for each state, and the word of it. The marks and the words come from
// `crates/domain/src/mark.rs` through the generated types, so a component asks for them here and has
// no table of its own. The states at the end belong to a screen and do not travel:
// `crates/render/src/mark.rs` is their twin, and `run_words.json` holds both to the same words.
//
// A mark says how a thing stands and never why. Its drawing is `Sign`, and its color is in the
// stylesheet of that component.

import {
  type DecisionKind,
  MARK_WORDS,
  MARKS,
  type Mark,
  OWN_WORDS,
  WAITING_WORDS,
} from "../protocol/generated";

/** Who must answer what waits for a person. `unknown` is for what anybody may read. */
export type Answerer = keyof typeof WAITING_WORDS;

/** Who must answer a decision, from what the server says of the reader. */
export function answererOf(canResolve: boolean | null | undefined): Answerer {
  return canResolve === false ? "approver" : "reader";
}

/** The word of a mark by itself, for whoever must answer it. */
export function markWord(mark: Mark, answerer: Answerer = "reader"): string {
  return mark === "needs_you" ? WAITING_WORDS[answerer] : MARK_WORDS[mark];
}

/** The states of a set, as a word or as the object of a type that says more than its kind. */
export type StateOf<Set extends StateSet> =
  keyof (typeof ALL_MARKS)[Set] | { readonly kind: keyof (typeof ALL_MARKS)[Set] } | Waits;

/** A state that waits for a decision has the mark of the kind of that decision. */
type Waits = { readonly kind: "waiting" | "open"; readonly on: DecisionKind };

export function markOf<Set extends StateSet>(set: Set, state: StateOf<Set>): Mark {
  if (typeof state === "object" && "on" in state) return MARKS.DecisionKind[state.on];
  return (ALL_MARKS[set] as Readonly<Record<string, Mark>>)[kindOf(state)] as Mark;
}

/** What a screen says of a state: its own word when it says more than its mark does. */
export function wordOf<Set extends StateSet>(
  set: Set,
  state: StateOf<Set>,
  answerer: Answerer = "reader",
): string {
  if (typeof state === "object" && "on" in state) return wordOf("DecisionKind", state.on, answerer);
  const words: Readonly<Record<string, string>> = ALL_WORDS[set];
  return words[kindOf(state)] ?? markWord(markOf(set, state), answerer);
}

/** A state with its mark and its word, for whoever paints or counts it. */
export interface Marked {
  readonly mark: Mark;
  readonly word: string;
}

/** A mark by itself, where what has it is no state of one set. */
export function markedAs(mark: Mark, answerer: Answerer = "reader"): Marked {
  return { mark, word: markWord(mark, answerer) };
}

export function marked<Set extends StateSet>(
  set: Set,
  state: StateOf<Set>,
  answerer: Answerer = "reader",
): Marked {
  return { mark: markOf(set, state), word: wordOf(set, state, answerer) };
}

function kindOf(state: PropertyKey | { readonly kind: PropertyKey }): string {
  return String(typeof state === "object" ? state.kind : state);
}

/** The states that only a screen has. */
export const SCREEN_MARKS = {
  // by hand: how the run of a window stands for whoever reads it
  Standing: {
    running: "running",
    needs_you: "needs_you",
    waiting_for_approver: "needs_you",
    watching_pull_request: "running",
    resumes_later: "running",
    stopped: "stopped",
    delivered: "done",
    finished_without_changes: "not_needed",
    closed: "not_needed",
  },
  Asks: {
    nothing: "stopped",
    decision: "needs_you",
    questions: "needs_you",
    failure: "failed_needs_you",
  },
  // by hand: what this machine knows of a receipt
  ReceiptStanding: {
    not_verified: "not_started",
    checking: "running",
    verified: "done",
    unavailable: "not_needed",
    failed: "failed",
  },
  // by hand: a message of the person on its way to the daemon
  MessageState: {
    sending: "running",
    accepted: "done",
    not_sent: "failed",
  },
  // by hand: whether this machine has the notes of the person
  NoteStanding: {
    kept: "done",
    marked: "done",
    keeping: "running",
    not_kept: "failed",
    private: "not_needed",
  },
  // by hand: a call of a tool, whose session may be over
  CallStatus: {
    running: "running",
    finished: "done",
    failed: "failed",
    incomplete: "stopped",
  },
} as const satisfies Record<string, Record<string, Mark>>;

const SCREEN_WORDS = {
  Standing: {
    waiting_for_approver: WAITING_WORDS.approver,
    watching_pull_request: OWN_WORDS.DecisionKind.pull_request,
    resumes_later: OWN_WORDS.RunStatus.held,
    delivered: OWN_WORDS.RunOutcome.delivered,
    finished_without_changes: OWN_WORDS.RunOutcome.no_changes,
    closed: OWN_WORDS.RunStatus.closed,
  },
  Asks: {},
  ReceiptStanding: {},
  // by hand: the words of the states that only a screen has
  MessageState: { sending: "sending", accepted: "accepted by Yunta", not_sent: "not sent" },
  NoteStanding: {},
  CallStatus: { incomplete: "incomplete" },
} as const satisfies {
  [Set in keyof typeof SCREEN_MARKS]: Partial<Record<keyof (typeof SCREEN_MARKS)[Set], string>>;
};

const ALL_MARKS = { ...MARKS, ...SCREEN_MARKS };
const ALL_WORDS = { ...OWN_WORDS, ...SCREEN_WORDS };

export type StateSet = keyof typeof ALL_MARKS;
