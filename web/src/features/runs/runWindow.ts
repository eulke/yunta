// What the window of a run holds, sends and says: the state machine the web paints, with no RPC,
// no clock, no painting and no key names.
//
// `RunWindow` in `crates/render/src/run_window.rs` is its twin, which the terminal and the desktop
// paint, and says why each rule is what it is. `crates/testkit/data/run_window_script.json` is the
// script that proves both: a rule every screen shares is a case there, and a change to one twin is
// a change to the other.
//
// One `RunWindow` is one run for one reader. What a person does goes in through `act`, what the
// daemon answers through one method per answer, and a `Reaction` comes out: the calls to send,
// where the focus goes and what the screen opens. Everything a screen paints is read from the
// other methods, already in words. A call that can be answered out of order carries a ticket, and
// its answer brings it back.
//
// The page alone lets go of its memory when it reloads, so this twin also gives what the person
// wrote and did not send (`written`) and takes it back (`restore`).

import { type Breakdown, breakdownOf, doneOf, type Noun, totalOf } from "../../lib/breakdown";
import { formatAgentProfileChange, isLive, partKey, resumes, shortRunId } from "../../lib/format";
import { marked, markedAs, type SCREEN_MARKS, wordOf } from "../../lib/marks";
import { inlineText, presentInline } from "../../lib/presentError";
import { counted } from "../../lib/words";
import { hasMinimumRole } from "../../protocol/client";
import {
  type Addressee,
  type AddresseeKind,
  CAP_KINDS,
  CAP_NOUNS,
  type CapKind,
  type ChangedFile,
  type CheckFailure,
  type ChecksState,
  type ConfigDriftView,
  type DecisionDeadline,
  type DecisionGetParams,
  type DecisionKind,
  type DecisionMarkOpenedParams,
  type DecisionMenuEntry,
  type DecisionNoteParams,
  type DecisionResolveParams,
  type DecisionResolveResult,
  type DecisionState,
  type DecisionSummaryView,
  type DecisionView,
  type ExactModel,
  type FindingView,
  type GrantProposalView,
  type HowFar,
  type LeewayOption,
  type LimitReachedView,
  type Measure,
  type Meter,
  type MeterBar,
  type MeterLevel,
  type MethodMap,
  type ModelPick,
  type NoteDestination,
  type NoteView,
  type NotInThePlan,
  type OutsidePlanChoice,
  type Part,
  type PartNote,
  type Passage,
  type PlanApproval,
  type PlanFitView,
  type ProtocolError,
  type ProviderModelsView,
  type ProviderQuotasParams,
  type ProviderQuotasView,
  type ProviderStatusView,
  type QuestionItem,
  type ReferenceTarget,
  type Refresh,
  type Role,
  RUN_ONLY_CAP_KINDS,
  type RunDeleteParams,
  type RunFollows,
  type RunGrantParams,
  type RunGrantPreviewParams,
  type RunGrantResult,
  type RunIdParams,
  type RunReference,
  type RunResumeParams,
  type RunResumeResult,
  type RunStartParams,
  type RunStartResult,
  type RunSyncParams,
  type RunThread,
  type RunView,
  type RunVoiceParams,
  type SessionMessageParams,
  type SideChat,
  type SideChatAskParams,
  type SideChatExchange,
  type SideChatGetParams,
  type StandInView,
  type StoppedSessionView,
  type StopReason,
  type ThreadEntry,
  type ThreadEntryBody,
  type ToolCallView,
  type VoiceMessage,
  type WrittenAmount,
} from "../../protocol/generated";
import { isOlder } from "../../protocol/toldRuns";
import { modelWords } from "../models/model";
import type { ModelsView, PickerAction } from "../models/modelPicker";
import { type ModelPill, NextModel, sameModelButton } from "../models/nextModel";
import {
  type AgentProfileIdentity,
  type Along,
  conversationOf,
  type Entry,
  figureOfStandIn,
  inARow,
  isSameModel,
  plainFigure,
  profileOf,
  type Relay,
  type Writer,
} from "../models/relay";
import { capital } from "../models/words";
import { presentStartError } from "../new-run/newRun";
import { startsAgain } from "./limitWords";
import { closestLimit, limitToRaise, watchingPullRequest } from "./runView";
import { about, due, span } from "./timeWords";
import {
  byModel,
  drawnAgainst,
  type ModelRow,
  type NamedAmount,
  type PlanWindow,
  partsOf,
  planWindows,
  usedSays,
  whoPays,
} from "./usageWords";

/** The button of the row of an open decision that is not in the box. */
export const ANSWER = "Answer";
/** The button that reads the run again after it moved under a confirmation. */
export const READ_AGAIN = "Read again";
/** The two buttons of a message that did not arrive. */
export const SEND_AGAIN = "Send again";
export const TAKE_BACK = "Edit";
/** The button of the line that says a worker was lost. */
export const RESUME_FROM_CHECKPOINT = "Resume from checkpoint";
/**
 * The heading over what a published operation was given. Somebody outside wrote those values, so
 * the screen paints them with its own way to show a hidden character.
 */
export const UNCHECKED_INPUTS =
  "Nobody checked the values submitted for this operation. Verify them before you sign.";
export const SIDE_CHAT_INTRO =
  "Ask what it's doing, why, or what comes next. This chat reads the run and can't change it. Only you see it.";

/** A key pressed twice by a tired hand falls inside 400 ms, and a person who read a line does not. */
export const ARMED_AFTER_MS = 400;
/**
 * A session that works and says nothing for five seconds may be talking to another daemon of the
 * same server, whose live frames never come here.
 */
export const SILENT_AFTER_MS = 5_000;

const RETRY_WAITS = "Retry recorded. The step runs again when you resume.";
/** The option of a failure that runs its step again, the one that takes a model. */
const RETRY = "retry";
/** What a grant is called while its amount is the one a person wrote and the daemon has not read. */
const GRANT_AS_WRITTEN = "Grant this amount";
/** The button of the usage card that adds to the limit. */
export const RAISE_THE_LIMIT = "Raise the limit";
/** The button of the usage card that opens the record at its usage. */
export const OPEN_USAGE = "Open Usage";
const DROPPED = "The connection dropped before Yunta answered.";
const MOVED = "The run moved while this was open. Read it again before you sign.";
const NOBODY_KNOWS = "Nobody knows whether it counted. Read it again before you sign.";
/** Why words for a decision went nowhere, when somebody else's answer closed it. */
const ANSWERED_BEFORE = "It was answered before you sent this.";
const ALREADY_ANSWERED = "What you were about to sign is already answered.";
/** What a quoted line stands for when the person sends work back with no word of their own. */
const SEE_THE_PLACE = "See the quoted line.";
/** Up to this many calls, a group shows them all: folding two saves nobody a line. */
const SHOWN_WHOLE = 2;
/** More than three suggestions are a menu to read instead of a question to ask. */
const SUGGESTIONS_SHOWN = 3;
/** How many characters of a checkpoint tell it from another on a line. */
const SHORT_DIGEST_CHARS = 12;

type ActMethod =
  | "session.steer"
  | "run.sync"
  | "run.stop"
  | "run.resume"
  | "run.close"
  | "run.delete"
  | "run.grant"
  | "side_chat.ask"
  | "config.save";

/** What stands for the box while a command runs, or while whom to write to next is on its way. */
export const NOBODY_WORKS = "No agent is working now.";
/** The last line over the text while what can be done is on its way, for a moment. */
export const READING_OPTIONS = "Reading what it offers…";

/** The least role of each act, held to the protocol's own by the type. */
const LEAST_ROLE: { readonly [M in ActMethod]: MethodMap[M]["minRole"] } = {
  "session.steer": "runner",
  "run.sync": "runner",
  "run.stop": "runner",
  "run.resume": "runner",
  "run.close": "runner",
  "run.delete": "admin",
  "run.grant": "approver",
  "side_chat.ask": "runner",
  "config.save": "admin",
};

/** Names one call until its answer comes. */
export type Ticket = number;

/** How the screen reaches the daemon. */
export type Link =
  | { readonly kind: "online" }
  | { readonly kind: "offline" }
  /** Back, and still behind what the run did meanwhile. */
  | { readonly kind: "resyncing" }
  /** The daemon answers and takes no work. */
  | { readonly kind: "maintenance"; readonly reason: string };

/** Something of the evidence a person points at, to quote it or to ask about it. */
export interface Quoted {
  readonly part: Part;
  readonly passage: Passage | null;
  /** The plan it is of. `null` for a changed file and a finding. */
  readonly document: string | null;
  /** The line is one the run took out, numbered as the base has it. */
  readonly removed: boolean;
  /** What it says: the line, the title of the step, the choice. */
  readonly words: string;
}

type Audience = "agent" | "side_chat";

export type Action =
  /**
   * The window shows, or its page comes back to the front. Reads everything it paints: what a
   * person edits outside, like the configuration, moves no run.
   */
  | { readonly kind: "open" }
  /** The person goes elsewhere. What they wrote stays. */
  | { readonly kind: "leave" }
  /** Brings an open decision to the box: its address, its row, `1 of 2 decisions`. */
  | { readonly kind: "go_to"; readonly decision: string }
  | { readonly kind: "write_to"; readonly to: AddresseeKind }
  | { readonly kind: "address_message"; readonly audience: Audience }
  | { readonly kind: "write"; readonly text: string }
  /** `Quote in note`, or in what the box takes. */
  | { readonly kind: "quote"; readonly place: Quoted }
  /**
   * A link of a plan's card leaves `text` on `place`, for the next answer. The same press again
   * takes it out.
   */
  | { readonly kind: "note"; readonly place: Quoted; readonly text: string }
  | { readonly kind: "drop_quote" }
  | { readonly kind: "keep_note" }
  /** Brings a private note back to the box. */
  | { readonly kind: "open_note"; readonly note: KeptNote }
  | { readonly kind: "remove_note"; readonly note: KeptNote }
  /** Answers a question of a decision, or takes the answer back. */
  | {
      readonly kind: "answer_question";
      readonly decision: string;
      readonly question: string;
      readonly answer: string | null;
    }
  | { readonly kind: "set_amount"; readonly amount: string }
  /** How far the run goes by itself once the plan in the box is approved. */
  | { readonly kind: "leeway"; readonly act: LeewayAct }
  | { readonly kind: "press"; readonly press: Press }
  | { readonly kind: "pick"; readonly item: MenuAct }
  /** The model a stopped session goes on with. */
  | { readonly kind: "model"; readonly act: ModelAct }
  | { readonly kind: "resume_from_checkpoint" }
  /** What `Raise a limit…` raises, while it asks. */
  | { readonly kind: "set_limit"; readonly cap: CapKind; readonly node: string | null }
  /** The check that goes on without opening every place. */
  | { readonly kind: "accept"; readonly on: boolean }
  | { readonly kind: "confirm" }
  /** Leaves the confirmation. The box is as it was. */
  | { readonly kind: "back" }
  | { readonly kind: "read_again" }
  | { readonly kind: "send_again"; readonly ticket: Ticket }
  /** Puts a message that did not arrive back in the box. */
  | { readonly kind: "take_back"; readonly ticket: Ticket }
  /**
   * A place of what a decision shows is open in the evidence. `document` is the plan it is of, when
   * the screen knows it: the same part of another round is another place.
   */
  | { readonly kind: "opened"; readonly part: Part; readonly document: string | null }
  /** The row of this session is open: what it says shows. */
  | { readonly kind: "listen_to"; readonly session: string }
  | { readonly kind: "stop_listening"; readonly session: string }
  | { readonly kind: "read_further_back"; readonly session: string }
  | { readonly kind: "chat"; readonly act: ChatAct }
  /** The card of the run's meter. */
  | { readonly kind: "usage"; readonly act: UsageAct };

export type UsageAct =
  | "open"
  | "close"
  /** `RAISE_THE_LIMIT`. */
  | "raise_the_limit"
  /** `OPEN_USAGE`. */
  | "open_record";

export type LeewayAct =
  /** Opens the options, or closes them. */
  | { readonly kind: "show"; readonly open: boolean }
  /** Picks one. They stay open: a screen closes them after a pick with the mouse. */
  | { readonly kind: "pick"; readonly choice: OutsidePlanChoice };

export type ModelAct =
  | { readonly kind: "open" }
  | { readonly kind: "step"; readonly step: PickerAction }
  /** Closes it, which settles on the model it shows. */
  | { readonly kind: "close" };

export type ChatAct =
  | { readonly kind: "open" }
  | { readonly kind: "close" }
  | { readonly kind: "write"; readonly text: string }
  /** `Ask about this`: the next question is about this place. */
  | { readonly kind: "about"; readonly place: Quoted }
  | { readonly kind: "drop_about" }
  /** Asks what is written, or the question a quoted place asks by itself. */
  | { readonly kind: "ask" }
  | { readonly kind: "suggest"; readonly question: string }
  | { readonly kind: "stop" }
  /** Asks a question that failed, or that somebody stopped, once more. */
  | { readonly kind: "ask_again"; readonly id: number }
  /** Puts the draft of an answer in the run's box. */
  | { readonly kind: "use_draft"; readonly id: number };

/** An entry of the header's menu. The last four are the screen's own: the model names them. */
export type MenuAct =
  | "refresh_pull_request"
  | "raise_limit"
  | "stop"
  | "close"
  | "delete"
  | "open_workflow"
  | "copy_link"
  | "copy_run_id"
  | "compare_in_health";

export interface MenuItem {
  readonly does: MenuAct;
  readonly label: string;
}

/**
 * A request to the daemon. The ticket goes back with the answer. Each names the method that takes its
 * answer; a refusal goes to the one beside it (`runUnread`, `messageRefused`, `answerRefused`,
 * `questionRefused`), and to `refused` where there is none.
 */
export type Call =
  /** `run.get`, answered by `runRead`. */
  | { readonly kind: "read_run"; readonly params: RunIdParams }
  /** `run.thread`, answered by `threadRead`. */
  | { readonly kind: "read_thread"; readonly params: RunIdParams }
  /** `decision.get`, answered by `decisionRead`. */
  | { readonly kind: "read_decision"; readonly ticket: Ticket; readonly params: DecisionGetParams }
  /** `run.voice`, answered by `voiceRead`. */
  | { readonly kind: "read_voice"; readonly params: RunVoiceParams }
  /** `decision.note`, answered by `noteKept`. */
  | { readonly kind: "keep_note"; readonly ticket: Ticket; readonly params: DecisionNoteParams }
  /** `decision.mark_opened`. Nothing waits for its answer. */
  | { readonly kind: "mark_opened"; readonly params: DecisionMarkOpenedParams }
  /** `session.steer`, answered by `messageAccepted`. */
  | { readonly kind: "steer"; readonly ticket: Ticket; readonly params: SessionMessageParams }
  /** `decision.resolve`, answered by `answered`. */
  | { readonly kind: "resolve"; readonly ticket: Ticket; readonly params: DecisionResolveParams }
  /** `session.interrupt`, answered by `interrupted`. */
  | { readonly kind: "interrupt"; readonly params: SessionMessageParams }
  /** `run.stop`, answered by `runActed`, like the one below. */
  | { readonly kind: "stop"; readonly params: RunIdParams }
  | { readonly kind: "close"; readonly params: RunIdParams }
  /** `run.resume`, answered by `resumed`. */
  | { readonly kind: "resume"; readonly params: RunResumeParams }
  /** `run.grant`, answered by `granted`. */
  | { readonly kind: "grant"; readonly params: RunGrantParams }
  /** `run.delete`, answered by `deleted`. */
  | { readonly kind: "delete"; readonly params: RunDeleteParams }
  /** `run.start`, answered by `started`. */
  | { readonly kind: "start"; readonly params: RunStartParams }
  /** `run.sync`, answered by `runRead`. */
  | { readonly kind: "sync"; readonly params: RunSyncParams }
  /** `side_chat.get`, answered by `chatRead`: with an `after`, once the chat says more. */
  | { readonly kind: "read_chat"; readonly params: SideChatGetParams }
  /** `side_chat.ask`, answered by `questionTaken`. */
  | { readonly kind: "ask"; readonly params: SideChatAskParams }
  /** `side_chat.stop`, answered by `chatRead`. */
  | { readonly kind: "stop_chat"; readonly params: RunIdParams }
  /** `provider.models`, answered by `modelsRead`. Its error goes to `modelsUnread`. */
  | { readonly kind: "read_models"; readonly refresh: Refresh }
  /** `provider.status`, answered by `providersRead`. Nothing waits for its answer. */
  | { readonly kind: "read_providers" }
  /** `provider.quotas`, answered by `quotasRead`. Its error goes to `quotasUnread`. */
  | {
      readonly kind: "read_quotas";
      readonly refresh: Refresh;
      readonly params: ProviderQuotasParams;
    }
  /** `run.grant_preview`, answered by `grantPreviewed`. Its error goes to `grantUnpreviewed`. */
  | {
      readonly kind: "preview_grant";
      readonly ticket: Ticket;
      readonly params: RunGrantPreviewParams;
    };

/** Where the keyboard goes: the end of the box's text, the confirmation, the side chat's text. */
export type Focus = "text" | "confirmation" | "chat_text";

/** Something only the screen can open. */
export type Opens =
  /** The window of the run that follows this one, which says the warnings of its start. */
  | { readonly kind: "run"; readonly run: string; readonly warnings: readonly string[] }
  /** New run, holding this run's follow-up: the daemon needs more than a text. */
  | { readonly kind: "new_run"; readonly follows: string; readonly request: string }
  /** The run is gone, and its window with it. */
  | { readonly kind: "runs" }
  /** The record of this run, at its usage. */
  | { readonly kind: "usage" };

/** What an act or an answer asks of the screen. */
export interface Reaction {
  /** In order. */
  readonly send: readonly Call[];
  /** `null` leaves it. */
  readonly focus: Focus | null;
  /** The thread goes to its end: the person did something to the run, and it shows there. */
  readonly toTheEnd: boolean;
  readonly open: Opens | null;
}

/** How a line reads. Its words already say it. */
export type LineTone = "plain" | "good" | "caution" | "bad";

export interface TonedLine {
  readonly tone: LineTone;
  readonly text: string;
  /** The file whose change its words open. */
  readonly opens?: string;
}

/** The run's status as its reader meets it. */
export type Standing = keyof (typeof SCREEN_MARKS)["Standing"];

/** `Needs you`, `Finished without changes`. */
function standingSays(standing: Standing): string {
  return capital(wordOf("Standing", standing));
}

export interface Header {
  readonly title: string;
  readonly standing: Standing;
  /** The standing in words. One that waits for a day says which: `Resumes Friday at 9:30`. */
  readonly says: string;
  /** Whether the run needs the reader and when. Empty until the thread arrives. */
  readonly calm: string;
  readonly menu: readonly MenuItem[];
  /** What is wrong between the reader and the run, one line each. */
  readonly lines: readonly TonedLine[];
  /** The last line says a worker was lost, and the reader may resume from its checkpoint. */
  readonly offersCheckpoint: boolean;
}

/** What the card of the run's meter shows, from top to bottom. */
export interface UsageCard {
  /** With what is left of the limit. */
  readonly meter: Meter;
  /**
   * What the line of the meter does not say: the parts of its bar, when it has more than one, and
   * the limit, when it is in both measures.
   */
  readonly parts: readonly NamedAmount[];
  readonly models: readonly ModelRow[];
  readonly plans: readonly PlanWindow[];
  readonly whoPays: string | null;
  /** It offers `RAISE_THE_LIMIT`. */
  readonly raisesTheLimit: boolean;
}

/** The amount of a step, beside its time. */
export type StepAmount =
  | { readonly kind: "cost"; readonly says: string }
  /** What its agent used of a limit of its own. */
  | { readonly kind: "of_its_limit"; readonly meter: Meter };

/** An open decision that is not in the box. */
export interface WaitingDecision {
  readonly decision: string;
  readonly question: string;
  /** What to know before an answer, a line each. */
  readonly detail: string;
  readonly caution: string | null;
  readonly notInThePlan: NotInThePlan | null;
  /** The reader is who answers it, or one of them. */
  readonly answerable: boolean;
}

/** A button of the box. */
export type Press =
  | { readonly kind: "send" }
  | { readonly kind: "interrupt" }
  | { readonly kind: "option"; readonly option: string }
  | { readonly kind: "ask_in_side_chat" }
  | { readonly kind: "start_over" }
  /** Goes on with the stopped run and the model it has. */
  | { readonly kind: "resume" }
  /** Goes on with the model on the pill: resumes the run, or answers its failure with a retry. */
  | { readonly kind: "continue" }
  | { readonly kind: "start_follow_up" }
  /** Opens New run with what a start from here lacks. */
  | { readonly kind: "set_up_follow_up" };

export interface Button {
  readonly press: Press;
  readonly label: string;
  /** Where an option leads and which way it takes the run. */
  readonly to: { readonly node: string; readonly direction: "forward" | "return" } | null;
  /** The one the box's own key presses. A box has one at most. */
  readonly main: boolean;
  /** Somebody recommends this option. The box says who and why. */
  readonly recommended: boolean;
  /** Why it is off. A withheld option can be pressed all the same: it asks the daemon again. */
  readonly off: string | null;
  /** The model it goes on with, on a control painted before the button, which opens the picker. */
  readonly model: ModelPill | null;
}

export interface Recipient extends AgentProfileIdentity {
  readonly id: string;
  readonly to: AddresseeKind;
  readonly label: string;
  readonly chosen: boolean;
}

function recipientAgentProfile(run: RunView, to: AddresseeKind): AgentProfileIdentity {
  switch (to.kind) {
    case "session":
      return profileOf(run.sessions.find(({ id }) => id === to.session));
    case "next_agent": {
      const seats = run.route.nodes.find(({ path }) => path === to.node)?.seats;
      return profileOf(seats?.length === 1 ? seats[0] : undefined);
    }
    case "decision":
    case "next_run":
      return { agent_profile: null, icon: null };
  }
}

/** The amount that raises a limit, filled with what the engine proposes. */
export interface AmountField {
  readonly label: string;
  readonly text: string;
  /** What the engine proposes, which an empty field sends. */
  readonly proposed: string;
  /**
   * The amounts to tap, each with `set_amount`, which signs nothing. Empty for a limit that counts
   * neither dollars nor tokens.
   */
  readonly choices: readonly { readonly amount: string; readonly chosen: boolean }[];
  /**
   * Where the amount of the field leaves the limit. `null` while nobody said it: the daemon words
   * it for the amounts to tap, and for another one when it reads it.
   */
  readonly granted: Granted | null;
}

/** Where a grant leaves the limit it raises. */
export interface Granted {
  /** `New limit $32, $5.55 left`. */
  readonly line: string;
  /** The meter as it would be. `null` for a limit of every session, which no meter shows. */
  readonly meter: Meter | null;
  /**
   * Where the limit stands before it, in the unit of the meter's bar, for the mark that shows how
   * far it moves.
   */
  readonly was: number | null;
}

/** The plan a person is about to approve, or the one the run is at, may not fit in its limit. */
export interface PlanFit {
  readonly title: string;
  /** `$9.40 left. At the average so far, the 4 steps that did not start may use about $11.20.` */
  readonly line: string;
  /** What the run used of that limit. */
  readonly meter: Meter;
  /**
   * What the rest of the plan may use, after what the run used and in the unit of the meter's bar:
   * the one length that is an estimate.
   */
  readonly expected: number;
}

/** How far the run goes by itself once the plan is approved, under the heading of the box. */
export interface LeewayField {
  /** Its `opens` is the control: it opens the options and closes them. */
  readonly line: HowFar;
  /** The options, while they are open. */
  readonly options: {
    /** `Only for this plan`. */
    readonly title: string;
    readonly rows: readonly LeewayRow[];
  } | null;
}

/** One way for the run to go on. Exactly one of them is picked. */
export interface LeewayRow {
  readonly choice: OutsidePlanChoice;
  readonly name: string;
  readonly says: string;
  readonly picked: boolean;
  /** Why nobody can pick it here. */
  readonly blocked: string | null;
}

export type NoteStanding =
  /** The daemon has it, and it goes with any answer. `by` is `null` for the reader's own. */
  | { readonly kind: "kept"; readonly by: string | null }
  | { readonly kind: "keeping" }
  | { readonly kind: "not_kept"; readonly reason: string }
  /** Left with a link of the plan's card. It is in this window, and goes with any answer. */
  | { readonly kind: "marked" }
  /** In this window alone. */
  | { readonly kind: "private" };

/** A note above the text, with `open_note` and `remove_note`. */
export interface KeptNote {
  readonly part: Part;
  readonly passage: Passage | null;
  readonly place: string;
  readonly words: string;
  readonly standing: NoteStanding;
  /** What the row adds to its place and words. Empty for the reader's own note that goes. */
  readonly says: string;
  /** The reader can open it or take it away: a note of somebody else is theirs. */
  readonly editable: boolean;
}

/** What the box asks of a person, which its sign shows beside the heading. */
export type Asks = "nothing" | "decision" | "questions" | "failure";

/** The box, from top to bottom. */
export interface Writing {
  readonly kind: "writing";
  readonly to: AddresseeKind;
  readonly asks: Asks;
  /** What the last act did, and why a start was refused. */
  readonly done: readonly TonedLine[];
  /** In bold: the question of a decision, what the yes to a plan starts, `This run is stopped.` */
  readonly heading: string | null;
  /** Right under the heading, before the details. */
  readonly leeway: LeewayField | null;
  readonly details: readonly TonedLine[];
  /** What a published operation was given, under `UNCHECKED_INPUTS`. */
  readonly uncheckedInputs: Readonly<Record<string, string>>;
  /** `1 of 2 decisions`, and the one that switching brings. */
  readonly which: { readonly words: string; readonly next: string } | null;
  readonly mayNotFit: PlanFit | null;
  readonly amount: AmountField | null;
  readonly notes: readonly KeptNote[];
  /** The chip above the text. */
  readonly quote: string | null;
  readonly keepsNote: boolean;
  readonly text: string;
  readonly placeholder: string;
  /** Everybody it can write to, the chosen one included. */
  readonly recipients: readonly Recipient[];
  /** An answer or another run already says whom it is for unless there is a choice. */
  readonly shownRecipients: readonly Recipient[];
  /** The person can address an agent's draft to the private side chat, even before writing. */
  readonly mayAsk: boolean;
  /** What to know before writing: `From this run's branch`. */
  readonly note: string | null;
  /** In the order they stand: `Ask in side chat` first and apart, what goes forward last. */
  readonly buttons: readonly Button[];
  /** Why every button is off. */
  readonly off: TonedLine | null;
  /**
   * Why each button that is off is, in the order they stand and after its name where another one
   * stands beside it. Empty while `off` says it for all.
   */
  readonly whyOff: readonly string[];
}

export interface NoteGoing {
  readonly place: string;
  readonly words: string;
  readonly goes: TonedLine;
  /** What the agent there cannot do about it. */
  readonly warning: string | null;
}

/** A place of what a decision shows, by the name `decision.mark_opened` takes. */
export interface Place {
  readonly id: string;
  readonly label: string;
  readonly opened: boolean;
}

export interface Acknowledge {
  readonly heading: string;
  readonly places: readonly Place[];
  /** Beside the check, whose act is `accept`. */
  readonly words: string;
  readonly accepted: boolean;
}

export interface LimitForm {
  readonly caps: readonly { readonly cap: CapKind; readonly label: string }[];
  readonly cap: CapKind;
  /**
   * The steps whose own limit it can raise. Empty for a limit that is the run's alone, and the
   * whole run is no step.
   */
  readonly nodes: readonly string[];
  readonly node: string | null;
  readonly amount: AmountField;
  readonly placeholder: string;
}

/** What the box says before anything is signed, from top to bottom. */
export interface Confirmation {
  readonly kind: "confirming";
  readonly title: string;
  readonly lines: readonly TonedLine[];
  /** What a published operation was given, under `UNCHECKED_INPUTS`. */
  readonly uncheckedInputs: Readonly<Record<string, string>>;
  readonly answers: readonly TonedLine[];
  readonly notes: readonly NoteGoing[];
  /**
   * Where the grant that is about to be signed leaves the limit. The form of a limit a person
   * raises by themselves has its own, in its amount.
   */
  readonly granted: Granted | null;
  /** The places nobody opened, with the check that goes on without them. */
  readonly acknowledge: Acknowledge | null;
  readonly limit: LimitForm | null;
  /**
   * What it stands for: `fragua · 7KD2QX · revision 42`. Without the revision when it stands for
   * none.
   */
  readonly signs: string;
  /** The label of its button. */
  readonly confirm: string;
  readonly endsSomething: boolean;
  /** Why it cannot be signed at this time. */
  readonly blocked: string | null;
  /** When it can be, if nothing but its own delay blocks it. */
  readonly armedAt: number;
  /** It offers `READ_AGAIN`. */
  readonly readsAgain: boolean;
  readonly refused: string | null;
  readonly sending: boolean;
}

/** The place at the bottom of the window. */
export type WritingBox =
  /** The thread is on its way. */
  | { readonly kind: "reading" }
  /** The reader cannot write here. One line in place of the box. */
  | { readonly kind: "read_only"; readonly says: string }
  | Writing
  | Confirmation;

export type MessageState =
  | { readonly kind: "sending" }
  | { readonly kind: "accepted" }
  | { readonly kind: "not_sent"; readonly reason: string };

/** A bubble the thread does not have yet. */
export interface OutgoingMessage {
  readonly ticket: Ticket;
  readonly text: string;
  readonly state: MessageState;
  /** The line under it. */
  readonly says: string;
  /** It offers `SEND_AGAIN`. One that did not arrive always offers `TAKE_BACK`. */
  readonly sendsAgain: boolean;
}

export type QuestionControl =
  | { readonly kind: "text" }
  /** The values, each one its own answer. */
  | { readonly kind: "choice"; readonly values: readonly string[] }
  /** Answered with `true` and `false`, shown as `Yes` and `No`. */
  | { readonly kind: "yes_or_no" };

export interface QuestionRow {
  readonly id: string;
  readonly text: string;
  readonly control: QuestionControl;
  /** What it is answered with. Empty when nobody said anything. */
  readonly answer: string;
  /** `Required`, `Assumed`, or nothing. */
  readonly says: string;
}

/** The card with the questions of a decision, which stands in the thread. */
export interface QuestionsCard {
  readonly decision: string;
  /** Its questions, of which the answered ones are done: `✓ 2/3`. */
  readonly answered: Breakdown;
  readonly rows: readonly QuestionRow[];
}

/** An act on the run that asks once more. */
export type RunAct =
  /** Ends the turn of an agent. What is in the box goes with it. */
  | { readonly kind: "interrupt"; readonly session: string }
  | { readonly kind: "stop" }
  | { readonly kind: "resume" }
  | { readonly kind: "resume_from_checkpoint" }
  | { readonly kind: "close" }
  | { readonly kind: "delete" }
  | { readonly kind: "raise_limit" }
  /** Another run with what is in the box. */
  | { readonly kind: "start_over" };

export interface ToolRow {
  /** The first frame of it, which names it while it runs. */
  readonly seq: number;
  /** The last one, which says how it stands. */
  readonly frame: VoiceMessage;
  readonly call: ToolCallView;
  readonly status: "running" | "finished" | "failed" | "incomplete";
  /** The command, the file or the search it is about. Empty when nobody said. */
  readonly about: string;
  /** `1.2 s`. */
  readonly took: string | null;
}

/** Something a session said or did, in order. */
export type Said =
  | {
      readonly kind: "prose";
      /** The first frame of it, which names it while it grows. */
      readonly seq: number;
      readonly at: number;
      readonly text: string;
      /**
       * The model that wrote it, when the CLI put it in the place of the one that its session was
       * asked to run.
       */
      readonly standIn: StandInView | null;
    }
  /** The calls that one model made in a turn with nothing said between them. */
  | { readonly kind: "tools"; readonly calls: readonly ToolRow[] }
  /** What a command of a remote worker prints. */
  | { readonly kind: "output"; readonly seq: number; readonly text: string };

/** A line of what a row shows of one of its sessions. */
export type TalkLine =
  /** Another model comes in here, or came in before the row began. */
  | ({ readonly kind: "relay"; readonly along: Along } & Relay)
  | {
      readonly kind: "said";
      readonly said: Said;
      /** The model that wrote it, when it is not the one a person picked. */
      readonly by: string | null;
      /**
       * How far the line of its stretch goes beside it. `null` where the model a person picked is
       * at work.
       */
      readonly along: Along | null;
    };

/** The line of a session at work. */
export interface LiveLine {
  /** `Running cargo test`, `Edit src/retry.rs`. Empty until it uses a tool. */
  readonly does: string;
  /** `active now`, `active 12 s ago`. */
  readonly beat: string;
}

export interface ExchangeView {
  /** `null` while the question is on its way. */
  readonly id: number | null;
  /** The place it is about. */
  readonly about: string | null;
  readonly question: string;
  /** `Reading the diff`, while nothing is written yet. */
  readonly reading: string | null;
  /** Who wrote it, as `writtenIn` says. */
  readonly by: string | null;
  readonly answer: string;
  readonly cites: readonly RunReference[];
  /** `Add to my note`, or what it does with what the box takes. */
  readonly draft: string | null;
  /** What became of the draft. */
  readonly used: string | null;
  /** Why it has no answer, or that somebody stopped it. */
  readonly problem: string | null;
  readonly stops: boolean;
  readonly asksAgain: boolean;
  readonly copies: boolean;
}

export type ChatRow =
  /** Where the run was from here on. */
  | { readonly kind: "moment"; readonly words: string }
  | ({ readonly kind: "exchange" } & ExchangeView);

export interface ChatBox {
  readonly about: string | null;
  readonly text: string;
  readonly placeholder: string;
  readonly suggestions: readonly string[];
  /** Why nothing can be asked at this time, or why the daemon refused the last question. */
  readonly off: string | null;
  /** There is something to ask and it can go. What the daemon refused can go again. */
  readonly canAsk: boolean;
  /** What answers and what it cost. `null` when nothing can answer. */
  readonly cost: ChatCost | null;
}

/** What answers the side chat, and what it cost. */
export interface ChatCost {
  readonly answeredBy: string;
  /**
   * `$0.02 of $1 today`, or what this chat used where nothing limits a day. `null` when that is
   * nothing.
   */
  readonly amount: string | null;
  /** How close the day is to its limit. */
  readonly level: MeterLevel;
  readonly bar: MeterBar | null;
  /** For who hears it: `Haiku 5.5, $0.02 of $1, $0.98 left today`. */
  readonly reader: string;
}

/** What a person wrote to one addressee and did not send. */
export interface Draft {
  /** Whom it is for, kept with it because the daemon stops listing them when they go. */
  readonly to: AddresseeKind;
  /** What the daemon calls them: `To overflow · builder`. */
  readonly label: string;
  readonly addressed: string;
  text: string;
  /** An explicit choice for this message takes precedence over its punctuation. */
  audience?: Audience;
  quote: Quoted | null;
  /** Notes left with the links of the plan's card, one for each place. They go with an answer. */
  marked: readonly PlaceNote[];
  /** Notes on other places, put aside when the person quoted another one. Nobody else has them. */
  aside: PlaceNote[];
}

interface PlaceNote {
  readonly place: Quoted;
  readonly text: string;
}

/** What the page keeps of one decision the person did not finish with. */
interface WrittenAnswer {
  /** By question, only where the person said something. */
  readonly answers: Readonly<Record<string, string>>;
  readonly unsent: Unsent | null;
  /** `null` when they left the amount the engine proposes. */
  readonly amount: string | null;
  /** How far they let the run go by itself for this plan. `null` for what is in force. */
  readonly picked: OutsidePlanChoice | null;
  readonly keeping: readonly Omit<Keeping, "ticket">[];
  /** The last answer that went, while nobody knows what became of it. */
  readonly went: DecisionResolveParams | null;
}

/** Words of a person that nobody sent, and whom they are for: `Answer approve-plan`. */
interface Unsent {
  readonly addressed: string;
  readonly text: string;
}

/** A message that did not arrive, as a page keeps it. */
type WrittenMessage = Omit<Outgoing, "ticket" | "state"> & { readonly reason: string };

/** What the person wrote in the side chat. */
interface WrittenQuestion {
  readonly text: string;
  readonly about: Quoted | null;
  readonly asked: Asked | null;
}

/** What a page keeps of a window over a reload, which drops every connection it had. */
export interface Written {
  readonly drafts: Readonly<Record<string, Draft>>;
  /** Which addressed draft is in the box, even before the first word. */
  readonly chosen: string | null;
  /** By decision. */
  readonly answers: Readonly<Record<string, WrittenAnswer>>;
  readonly notSent: readonly WrittenMessage[];
  readonly start: SentStart | null;
  readonly question: WrittenQuestion | null;
}

// ---- What the parts share.

const NOTHING: Reaction = { send: [], focus: null, toTheEnd: false, open: null };

function send(call: Call): Reaction {
  return { ...NOTHING, send: [call] };
}

function focus(at: Focus): Reaction {
  return { ...NOTHING, focus: at };
}

function all(...reactions: readonly Reaction[]): Reaction {
  return {
    send: reactions.flatMap((reaction) => reaction.send),
    focus: reactions.findLast((reaction) => reaction.focus)?.focus ?? null,
    toTheEnd: reactions.some((reaction) => reaction.toTheEnd),
    open: reactions.findLast((reaction) => reaction.open)?.open ?? null,
  };
}

/** What the thread tells at its end, with what comes of it. */
const GO_TO_THE_RUN: ReadonlySet<Call["kind"]> = new Set<Call["kind"]>([
  "steer",
  "resolve",
  "interrupt",
  "stop",
  "close",
  "resume",
  "grant",
]);

function good(text: string): TonedLine {
  return { tone: "good", text };
}

function plain(text: string): TonedLine {
  return { tone: "plain", text };
}

function caution(text: string): TonedLine {
  return { tone: "caution", text };
}

/** What the change holds that no plan names. */
function beside({ says, opens }: NotInThePlan): TonedLine {
  return { ...caution(says), opens };
}

/** The model that the run took from what a person gave it: `Goes on with Haiku 5.5`. */
function goesOnWith(model: ExactModel | null | undefined): string[] {
  return model ? [`Goes on with ${modelWords(model)}`] : [];
}

function bad(text: string): TonedLine {
  return { tone: "bad", text };
}

function samePassage(a: Passage | null | undefined, b: Passage | null | undefined): boolean {
  return a?.start === b?.start && a?.end === b?.end;
}

interface At {
  readonly part: Part;
  readonly passage?: Passage | null | undefined;
}

/** A place of a plan has the same name in every round, so it counts with the plan it is of. */
type OfAPlan = At & Pick<Quoted, "document">;

function samePlace(a: At, b: At): boolean {
  return partKey(a.part) === partKey(b.part) && samePassage(a.passage, b.passage);
}

/** A read of which one is in flight at most, and one more waits. */
class Reading {
  private state: "idle" | "in_flight" | "queued" = "idle";

  get idle(): boolean {
    return this.state === "idle";
  }

  /** Whether to send the read. When one is in flight, the next goes out on its answer. */
  ask(): boolean {
    const sends = this.idle;
    this.state = sends ? "in_flight" : "queued";
    return sends;
  }

  /** An answer or a failure came. Whether the one that waited goes out. */
  done(): boolean {
    const queued = this.state === "queued";
    this.state = "idle";
    return queued;
  }

  forget() {
    this.state = "idle";
  }
}

// ---- Words.

/** In place of something that could not be read, with what to do about it. */
function unreadSays(what: string, error: ProtocolError): string {
  return `Could not read ${what}. ${presentInline(error)}`;
}

/** How long ago an agent was last heard: `active now`, `active 12 s ago`. */
function beat(heard: number, now: number): string {
  const silent = Math.max(0, now - heard);
  return silent < 2_000 ? "active now" : `active ${about(silent)} ago`;
}

interface LimitWords {
  /** Its name in the form that raises it. */
  readonly label: string;
  /** How a person writes an amount of it. */
  readonly example: string;
  /** Dollars or tokens. `null` for a limit the daemon previews no grant of. */
  readonly measure: Measure | null;
}

const LIMITS: Readonly<Record<CapKind, LimitWords>> = {
  cost: { label: "Cost of the run", example: "$5", measure: "cost" },
  tokens: { label: "Tokens of the run", example: "10M", measure: "tokens" },
  session_cost: {
    label: "Cost of one session",
    example: "$5",
    measure: "cost",
  },
  session_tokens: {
    label: "Tokens in one session",
    example: "10M",
    measure: "tokens",
  },
  wall_time: { label: "Wall time", example: "10m or 1h 30m", measure: null },
  visits: { label: "Visits of the run", example: "10", measure: null },
  memory: { label: "Memory", example: "512MiB", measure: null },
  processes: { label: "Processes", example: "10", measure: null },
  disk: { label: "Disk space", example: "512MiB", measure: null },
};

/**
 * The lines under a request that follows another run: the one that opens that run, and whose change
 * this one holds besides its own.
 */
export function followsSay({ run, includes }: RunFollows): readonly string[] {
  const change = includes === run ? "its change" : `the change of ${shortRunId(includes ?? "")}`;
  return [`Follows ${shortRunId(run)}`, ...(includes ? [`Includes ${change}`] : [])];
}

/** What was changed, in so many files and lines: `4 files · +36 −4`. */
export function changesSay(files: readonly ChangedFile[]): string {
  const added = files.reduce((sum, file) => sum + file.added, 0);
  const removed = files.reduce((sum, file) => sum + file.removed, 0);
  return `${counted(files.length, "file", "files")} · +${added} −${removed}`;
}

/** What repeated before a row of the thread and has no row of its own, oldest first. None of these
 *  holds others. */
export function insideOf({ body }: ThreadEntry): readonly ThreadEntry[] {
  return (body.kind === "step" || body.kind === "checks" ? body.inside : undefined) ?? [];
}

/** The line of a run of the checks: `tests · 1 check passed`, `Checks · 1 of 3 failed`. */
export function checksSay(
  label: string,
  state: ChecksState,
  passed: number,
  failed: number,
): string {
  const word = wordOf("ChecksState", state);
  const all = passed + failed;
  switch (state) {
    case "running":
      return `${label} · ${word}`;
    case "passed":
      return `${label} · ${counted(passed, "check", "checks")} ${word}`;
    case "asking":
    case "failed":
      // Its label is the name of the only one.
      return all < 2 ? `${label} ${word}` : `${label} · ${failed} of ${all} ${word}`;
  }
}

/** The checks of a delivery by how they came out. */
export function checksOf({
  state,
  passed,
  failed,
}: Pick<Extract<ThreadEntryBody, { kind: "checks" }>, "state" | "passed" | "failed">): Breakdown {
  return breakdownOf([
    ...Array.from({ length: failed }, () => marked("ChecksState", state)),
    ...Array.from({ length: passed }, () => marked("ChecksState", "passed")),
  ]);
}

/** How one check failed, beside its name: `exit 101`. */
export function failureSays({ exit_code: code }: CheckFailure): string {
  return code == null ? "did not finish" : `exit ${code}`;
}

/** What a check, a call or a command printed. */
export function printedSays(output: string | null | undefined): string {
  return output?.trim() ? output : "It printed nothing.";
}

/** Under a person's words to an agent, once they are with it. */
export function messageSays(to: string, interrupts: boolean): string {
  return `To ${to} · ${interrupts ? "Interrupted its turn" : "Accepted by Yunta"}`;
}

/**
 * What came of a decision: the line that stands for it, or what stands under the reader's own
 * words when they wrote some. `null` while it is open.
 */
export function decisionSays(state: DecisionState): string | null {
  // by hand: what was answered and by whom
  switch (state.kind) {
    case "open":
      return null;
    case "closed":
      return "Closed without a decision";
    case "answered": {
      const wrote = state.text != null || state.notes.length > 0;
      return wrote && state.by === "you signed"
        ? `You chose ${state.answer}`
        : `${state.answer} · ${state.by}`;
    }
  }
}

/** The rows of the card that says how the run ended, name and value. Empty for another entry. */
export function outcomeRows(entry: ThreadEntryBody): readonly (readonly [string, string])[] {
  if (entry.kind !== "outcome") return [];
  const rows: [string, string][] = [];
  if (entry.pull_request) rows.push(["Pull request", `#${entry.pull_request.number}`]);
  if (entry.delivery) {
    const failed = entry.delivery.failed_checks;
    rows.push(["Commit", entry.delivery.commit]);
    rows.push([
      "Checks",
      `${entry.delivery.passed_checks} passed${failed ? `, ${failed} failed` : ""} on this commit`,
    ]);
  }
  if (entry.branch && !entry.pull_request) rows.push(["Branch", entry.branch]);
  const decided = entry.decisions_by_reader;
  const by = decided ? `, ${counted(decided, "decision", "decisions")} by you` : "";
  rows.push(["Took", `${span(entry.took_ms)}${by}`]);
  if (entry.cost) rows.push(["Cost", entry.cost]);
  return rows;
}

/**
 * Why a run stopped, as the box says it under `This run is stopped.`, one line each. The thread says
 * who stopped it when a person did.
 */
function stopWords({ stop_reason: reason, limit_reached: limit }: RunView, now: number): string[] {
  switch (reason?.kind) {
    case undefined:
    case "person":
      return [];
    case "cap":
    case "project_limit": {
      if (!limit) return ["It reached a limit."];
      const again = startsAgain(limit, now);
      return [`${limit.title}: ${limit.says}.`, ...(again ? [again] : [])];
    }
    case "provider_limit":
      return [
        reason.come_back_at > now
          ? `Its provider has quota again ${due(reason.come_back_at, now)}.`
          : "Its provider had no quota left.",
      ];
    case "engine_fault":
      return [`Something failed inside Yunta (${reason.fault_id}).`];
  }
}

/** What to know before resuming a run whose limit still has no room. */
function stopsAgain({ title, room }: LimitReachedView, now: number): string | null {
  if (room.kind === "grant") {
    return room.given ? null : `${title}. Raise it first, or it stops there again.`;
  }
  return room.starts_at > now
    ? `${title}. It starts again ${due(room.starts_at, now)}, and until then the run stops there again.`
    : null;
}

/** The part itself, for one shown beside others. */
function inner(part: Part): Part {
  return part.kind === "qualified_shown" ? inner(part.inner) : part;
}

/** A place as a person reads it: `src/retry.rs:8`, `step cap`, `the plan`, `risks 2`. */
export function placeLabel(place: At): string {
  const { passage } = place;
  const part = inner(place.part);
  const lines = (between: string) => {
    if (!passage) return "";
    const { start, end } = passage;
    return `${between}${start === end ? start : `${start}-${end}`}`;
  };
  // by hand: the places of a plan, one of which is called as a state
  switch (part.kind) {
    case "changed_file":
    case "change":
    case "proof_file":
      return `${part.path}${lines(":")}`;
    case "decision":
      return `the whole decision${lines(" ")}`;
    case "plan":
      return `the plan${lines(" ")}`;
    case "claim":
      return `the claim${lines(" ")}`;
    case "why":
      return `the reason${lines(" ")}`;
    case "picture":
      return `the picture${lines(" ")}`;
    case "look_first":
      return `look first${lines(" ")}`;
    case "outcomes":
      return `outcomes${lines(" ")}`;
    case "how":
      return `how it works${lines(" ")}`;
    case "money":
      return `the money${lines(" ")}`;
    case "step":
      return `step ${part.step}${lines(" ")}`;
    case "proof":
      return `proof of ${part.step}${lines(" ")}`;
    case "shape":
      return `shape ${part.name}${lines(" ")}`;
    case "choices":
      return `the choices${lines(" ")}`;
    case "choice":
      return `choice ${part.id}${lines(" ")}`;
    case "risks":
      return `risks${lines(" ")}`;
    case "same":
      return `what stays the same${lines(" ")}`;
    case "left_out":
      return `left out${lines(" ")}`;
    case "unchecked":
      return `not checked${lines(" ")}`;
    case "findings":
      return `the findings${lines(" ")}`;
    case "finding":
      return `finding ${part.id}${lines(" ")}`;
    case "shown":
      return `section ${part.index}${lines(" ")}`;
    case "qualified_shown":
      return placeLabel({ part: part.inner, passage });
  }
}

/**
 * `words` under a line that says what they are about, where `name` says which place it is:
 * `> src/retry.rs:8  .min(MAX_RETRY_DELAY_MS)`.
 */
function under(place: Quoted, words: string, name = placeLabel(place)): string {
  const first = place.words.trim().split("\n")[0]?.trim() ?? "";
  return `${`> ${name}  ${first}`.trimEnd()}\n${words}`;
}

/** The same place, as a question of the side chat names it. */
function referenceTo(place: Quoted, entries: readonly ThreadEntry[]): RunReference {
  const target = (): ReferenceTarget | null => {
    const part = inner(place.part);
    const plan = place.document;
    switch (part.kind) {
      case "step":
      case "change":
      case "proof":
      case "proof_file":
        return plan ? { kind: "task", document: plan, task: part.step } : null;
      case "choice":
        return plan ? { kind: "choice", document: plan, choice: part.id } : null;
      case "finding":
        return { kind: "finding", id: part.id };
      case "changed_file":
        return place.passage
          ? { kind: "line", path: part.path, line: place.passage.start, removed: place.removed }
          : { kind: "file", path: part.path };
      default:
        return null;
    }
  };
  const itsPlan = (): ReferenceTarget | null => {
    const shown = entries.findLast(
      ({ body }) =>
        body.kind === "plan" && (place.document === null || body.document === place.document),
    );
    return shown ? { kind: "entry", id: shown.id } : null;
  };
  return { label: placeLabel(place), to: target() ?? itsPlan() ?? { kind: "record" } };
}

/** Names an addressee while the daemon words it again and again. */
function keyOf(to: AddresseeKind): string {
  switch (to.kind) {
    case "decision":
      return `decision:${to.decision}`;
    case "session":
      return `session:${to.session}`;
    case "next_agent":
      return `agent:${to.node}`;
    case "next_run":
      return NEXT;
  }
}

const NEXT = "next";

/** Who it is, out of `To overflow · builder`. */
function nameIn(label: string): string {
  return (label.split(" · ").at(-1) ?? label).replace(/^To /, "");
}

/** A text that asks for an answer rather than for work. */
function isAQuestion(text: string): boolean {
  return /[?？]\s*$/.test(text);
}

/** Whom a message is for, on the line under it: `To builder`, `Answer approve-plan`. */
function addressed({ to, label }: Addressee): string {
  const agent = to.kind === "session" || to.kind === "next_agent";
  return agent ? `To ${nameIn(label)}` : label;
}

function draftFor(to: Addressee): Draft {
  const { to: kind, label } = to;
  return {
    to: kind,
    label,
    addressed: addressed(to),
    text: "",
    quote: null,
    marked: [],
    aside: [],
  };
}

function append(draft: Draft, words: string) {
  const held = draft.text.trimEnd();
  draft.text = held ? `${held}\n${words}` : words;
}

/**
 * Everything a draft holds in one text, each note under the place it is about. Empty when the person
 * wrote nothing: a quote alone is not their words.
 */
function allOf({ text, quote, marked, aside }: Draft): string {
  const words = text.trim();
  const inTheBox = quote && words ? under(quote, words) : words;
  const notes = [inTheBox, ...[...marked, ...aside].map(({ place, text }) => under(place, text))];
  return notes.filter(Boolean).join("\n");
}

function isEmpty(draft: Draft | undefined): boolean {
  return !draft || (!draft.text.trim() && draft.quote === null && draft.marked.length === 0);
}

/** A recipient reserves the box before the first word, but cannot enable Send. */
function isUnused(draft: Draft | undefined): boolean {
  return !draft?.audience && isEmpty(draft);
}

/** What of `draft` did not go with `answer`. What `answer` says of a place can be several notes. */
function whatStays(draft: Draft, { text, notes = [] }: DecisionResolveParams): Draft {
  const { quote, marked } = draft;
  const words = draft.text.trim();
  const went = (place: At, said: string) =>
    notes.some((note) => samePlace(note, place) && note.text.includes(said));
  const inTheBox = quote ? went(quote, words) : text === words;
  return {
    ...draft,
    ...(inTheBox ? { text: "", quote: null } : {}),
    marked: marked.filter((note) => !went(note.place, note.text)),
  };
}

/** Everything the reader says of one place, in the one note an answer has room for. */
function noteOf({ part, passage }: At, said: readonly (string | null | undefined)[]): PartNote {
  const text = [...new Set(said.filter(Boolean))].join("\n");
  return { part, ...(passage ? { passage } : {}), text };
}

function buttonOf(press: Press, label: string, held: Partial<Button> = {}): Button {
  return {
    press,
    label,
    to: null,
    main: false,
    recommended: false,
    off: null,
    model: null,
    ...held,
  };
}

/** What a quote becomes where each addressee reads it. */
const QUOTES_IN: Readonly<Record<AddresseeKind["kind"], string>> = {
  decision: "note",
  session: "message",
  next_agent: "message",
  next_run: "request",
};

export function isAnAgent({ kind }: AddresseeKind): boolean {
  return kind === "session" || kind === "next_agent";
}

/**
 * The reasons of the buttons that are off, each one once. That something has to be written shows by
 * itself, so an empty box says it of no button that waits for words.
 */
function whyOff(to: AddresseeKind, buttons: readonly Button[], written: boolean): string[] {
  const others = buttons.filter(({ press }) => press.kind !== "ask_in_side_chat");
  const says = others.flatMap(({ press, label, off }) => {
    const shows = written || press.kind === "option" || to.kind === "next_agent";
    if (off === null || !shows) return [];
    return [others.length > 1 ? `${label}: ${off}` : off];
  });
  return [...new Set(says)];
}

// ---- Tools.

const STATUS: Readonly<Record<string, ToolRow["status"]>> = {
  tool_started: "running",
  tool_finished: "finished",
  tool_error: "failed",
};

function statusOf(kind: string): ToolRow["status"] {
  return STATUS[kind] ?? "incomplete";
}

/** What a call is about. Truncated JSON belongs in its details, never in a label. */
function preview(call: ToolCallView): string {
  const first = (text: string) => text.split("\n")[0] ?? "";
  if (call.command != null) return first(call.command);
  const args = call.arguments;
  if (args == null) return "";
  if (!/^[[{]/.test(args)) return first(args);
  try {
    const value: unknown = JSON.parse(args);
    if (Array.isArray(value)) return value.filter((path) => typeof path === "string").join(", ");
    const held = value as Record<string, unknown>;
    for (const key of ["file_path", "filePath", "pattern", "query", "path", "url"]) {
      const named = held[key];
      if (typeof named === "string") return first(named);
    }
  } catch {
    return "";
  }
  return "";
}

function doing(call: ToolCallView, status: ToolRow["status"]): string {
  const about = preview(call);
  const isCommand = call.command != null && about !== "";
  const what = isCommand ? about : [call.name, about].filter(Boolean).join(" ");
  // by hand: what the agent does with it, as a verb
  switch (status) {
    case "failed":
      return `Failed: ${what}`;
    case "running":
      return isCommand ? `Running ${what}` : what;
    default:
      return isCommand ? `Ran ${what}` : what;
  }
}

function duration(ms: number): string {
  if (ms < 1_000) return `${ms} ms`;
  const tenths = Math.floor((ms + 50) / 100);
  return `${Math.floor(tenths / 10)}.${tenths % 10} s`;
}

/** The calls of a group by how they stand, for the line over them: `7 tools · 1 failed`. `null` for a
 *  call alone, which says it itself. */
export function callsOf(calls: readonly ToolRow[]): Breakdown | null {
  return calls.length < 2
    ? null
    : breakdownOf(calls.map(({ status }) => marked("CallStatus", status)));
}

/** What is counted in a group of them. */
export const TOOLS: Noun = ["tool", "tools"];

/** What the row of a call says at its end: how it stands, unless it finished, and its time. */
export function callSays({ status, took }: ToolRow): string {
  const stands = status === "finished" ? null : wordOf("CallStatus", status);
  return [stands, took].filter(Boolean).join(" · ");
}

/** Everything a call holds, name and value. One with no result says why. */
export function callFacts({ call, status }: ToolRow): readonly (readonly [string, string])[] {
  const missing = { running: "Waiting for the tool…", incomplete: "No final status received." };
  const result =
    !call.result?.trim() && (status === "running" || status === "incomplete")
      ? missing[status]
      : printedSays(call.result);
  const facts: readonly (readonly [string, string | null | undefined])[] = [
    ["Tool", call.name],
    ["Command", call.command],
    ["Arguments", call.arguments],
    ["Exit code", call.exit_code == null ? null : String(call.exit_code)],
    // by hand: the name of what it gave back
    [status === "failed" ? "Error" : "Result", result],
  ];
  return facts.flatMap(([name, value]) => (value ? [[name, value] as const] : []));
}

/** Whether a group rests folded until a person opens it. A failed or running call always shows. */
export function restsFolded(calls: readonly ToolRow[]): boolean {
  return calls.length > SHOWN_WHOLE && calls.every((call) => call.status === "finished");
}

/** One session as the window hears it. */
class Listening {
  /** Its row is open. */
  open = false;
  /** What it said is read, since its row opened. */
  isRead = false;
  readonly reading = new Reading();
  /** As `run.voice` gives them, oldest first. */
  private kept: VoiceMessage[] = [];
  /** Above the last kept one, by `seq`. */
  private live: VoiceMessage[] = [];
  /** Reads what came before the first kept row. */
  earlier: string | null = null;
  /** That read is on its way. */
  readsEarlier = false;
  /** When it was last heard or read, by the reader's clock. */
  heardAt = 0;
  /** When the last thing it said was said. */
  spokeAt: number | null = null;
  unread: ProtocolError | null = null;

  /**
   * The rows stand in the order they started, and a call that took long ends after the ones below
   * it.
   */
  private get lastKept(): number {
    return this.kept.reduce((last, row) => Math.max(last, row.seq), 0);
  }

  /** The last thing it said, by its `seq`, or 0. */
  get last(): number {
    return Math.max(this.lastKept, this.live.at(-1)?.seq ?? 0);
  }

  hear(frame: VoiceMessage) {
    if (frame.seq <= this.lastKept || this.live.some((held) => held.seq === frame.seq)) return;
    const at = this.live.findIndex((held) => held.seq > frame.seq);
    this.live.splice(at < 0 ? this.live.length : at, 0, frame);
  }

  /**
   * Takes the last page. What was read further back stays when the page reaches it; when it does
   * not, something between the two is unknown and the older part goes, to be read back.
   */
  read(items: readonly VoiceMessage[], cursor: string | null) {
    const first = items[0];
    if (first) {
      const covered = (held: VoiceMessage) => held.first_seq >= first.first_seq;
      const reaches = cursor === null || this.kept.some(covered);
      this.kept = reaches ? this.kept.filter((held) => !covered(held)) : [];
    }
    if (this.kept.length === 0) this.earlier = cursor;
    this.kept.push(...items);
    const last = this.lastKept;
    this.live = this.live.filter((frame) => frame.seq > last);
    const spoke = items.map((row) => row.at);
    this.spokeAt = spoke.length > 0 ? Math.max(this.spokeAt ?? 0, ...spoke) : this.spokeAt;
  }

  readBack(items: readonly VoiceMessage[], cursor: string | null) {
    this.readsEarlier = false;
    this.earlier = cursor;
    this.kept.unshift(...items);
  }

  /** Whether frames between the kept rows and the live ones never came. */
  get missesSome(): boolean {
    const first = this.live[0];
    return first !== undefined && first.seq > this.lastKept + 1;
  }

  get lastCall(): VoiceMessage | undefined {
    return [...this.kept, ...this.live].findLast((frame) => frame.tool_call);
  }

  /**
   * The conversation: prose joined where nothing interrupts it, and the calls that one model made
   * in a turn, one after another, in one group. A call shows once, in its latest state, where it
   * started.
   */
  said(): Said[] {
    const said: (
      | { kind: "prose"; seq: number; at: number; text: string; standIn: StandInView | null }
      | { kind: "tools"; calls: ToolRow[] }
      | { kind: "output"; seq: number; text: string }
    )[] = [];
    let last: VoiceMessage | null = null;
    for (const frame of [...this.kept, ...this.live]) {
      const block = said.at(-1);
      const before: VoiceMessage | null = last;
      last = frame;
      if (frame.tool_call) {
        const row = rowOf(frame, frame.tool_call);
        const held = said.find(
          (group) => group.kind === "tools" && group.calls.some((call) => sameCall(call, row)),
        );
        if (held?.kind === "tools") {
          held.calls = held.calls.map((call) =>
            sameCall(call, row) ? { ...row, seq: call.seq } : call,
          );
        } else if (block?.kind === "tools" && goesWith(block.calls.at(-1), row)) {
          block.calls.push(row);
        } else {
          said.push({ kind: "tools", calls: [row] });
        }
      } else if (frame.kind !== "voice") {
        said.push({ kind: "output", seq: frame.seq, text: frame.text });
      } else if (
        block?.kind === "prose" &&
        before?.turn === frame.turn &&
        before?.seq === frame.seq - 1 &&
        sameWriter(block.standIn, frame.stand_in ?? null)
      ) {
        block.text += frame.text;
      } else {
        const { first_seq: seq, at, text, stand_in: standIn = null } = frame;
        said.push({ kind: "prose", seq, at, text, standIn });
      }
    }
    return said;
  }
}

/** Two answers are of one author only when all that their CLI said of it is the same. */
function sameWriter(one: StandInView | null, other: StandInView | null): boolean {
  if (one === null || other === null) return one === other;
  return (
    one.model_name === other.model_name &&
    one.from === other.from &&
    (one.effort ?? null) === (other.effort ?? null) &&
    (one.because ?? null) === (other.because ?? null)
  );
}

/** Something of a session, at its place `seq` among what a row shows of it. */
interface SaidThere extends Entry {
  readonly said: Said;
}

function saidThere(session: string, seq: number, said: Said): SaidThere {
  return { session, seq, writer: writerOf(said), said };
}

/** Which model of its session wrote it or ran it. */
function writerOf(said: Said): Writer {
  switch (said.kind) {
    case "prose":
      return said.standIn ?? "own";
    case "tools":
      // The reason can come after the first call.
      return said.calls.at(-1)?.frame.stand_in ?? "own";
    case "output":
      // A remote worker runs that command itself, in a session where no model says a word.
      return "own";
  }
}

/** Whether it says who wrote it. The line along a stretch tells its tools. */
function isSigned({ kind }: Said): boolean {
  return kind === "prose";
}

/** Something of a session that the run on screen does not have yet. */
function beforeItsRun(said: Said): TalkLine {
  const writer = writerOf(said);
  const by = isSigned(said) && writer !== "own" ? writer.model_name : null;
  return { kind: "said", said, by, along: null };
}

function rowOf(frame: VoiceMessage, call: ToolCallView): ToolRow {
  return {
    seq: frame.first_seq,
    frame,
    call,
    status: statusOf(frame.kind),
    about: preview(call),
    took: call.duration_ms == null ? null : duration(call.duration_ms),
  };
}

/** Two frames are of the same call only within one turn. */
function sameCall(a: ToolRow, b: ToolRow): boolean {
  return a.frame.turn === b.frame.turn && a.call.id === b.call.id;
}

/** Only consecutive calls of one model in the same turn share a group. */
function goesWith(last: ToolRow | undefined, { frame }: ToolRow): boolean {
  if (!last || last.frame.turn !== frame.turn) return false;
  const [one, other] = [last.frame.stand_in ?? null, frame.stand_in ?? null];
  return one && other ? isSameModel(one, other) : one === other;
}

// ---- Decisions.

/** `true` for `true` and `yes`, `false` for `false` and `no`, in any case. */
function yesOrNo(words: string): boolean | null {
  switch (words.trim().toLowerCase()) {
    case "true":
    case "yes":
      return true;
    case "false":
    case "no":
      return false;
    default:
      return null;
  }
}

interface Answer {
  readonly words: string;
  readonly assumed: boolean;
}

function shownAnswer(question: QuestionItem, words: string): string {
  const yes = question.type === "bool" ? yesOrNo(words) : null;
  return yes === null ? words : yes ? "Yes" : "No";
}

/** A note on its way to the daemon, or one it did not keep. */
interface Keeping {
  readonly ticket: Ticket;
  /** The decision it is for, as the line under a message says it: `Answer approve-plan`. */
  readonly addressed: string;
  readonly place: Quoted;
  readonly text: string;
  refused: string | null;
}

/** Whether `note` is the row of `held`, which the daemon did not keep. */
function isRowOf(note: KeptNote, held: Keeping): boolean {
  return held.refused !== null && samePlace(held.place, note) && held.text === note.words;
}

/** An answer that went, until the daemon says what became of it. */
interface Went {
  readonly params: DecisionResolveParams;
  /** `null` once the connection dropped with it on its way. */
  ticket: Ticket | null;
}

/** One decision, as the window holds it. */
class Desk {
  view: DecisionView | null = null;
  readonly reading = new Reading();
  /** The read whose answer is the one to keep. */
  asked: Ticket | null = null;
  unread: ProtocolError | null = null;
  /** By question, only where the person said something. */
  readonly answers = new Map<string, string>();
  /**
   * The same answers in one text, each under its question. It is written as they answer, because
   * nobody can read the questions of a decision that closed.
   */
  unsent: Unsent | null = null;
  /** The amount as the person left it. `null` holds what the engine proposes. */
  amount: string | null = null;
  /** How far the run goes by itself, for the plan it approves. `null` leaves what is in force. */
  picked: OutsidePlanChoice | null = null;
  leewayIsOpen = false;
  readonly opened = new Set<string>();
  keeping: Keeping[] = [];
  /** The notes sent to be kept or removed that the daemon did not answer. Each one moves the run. */
  readonly notesSent = new Set<Ticket>();
  /** The last answer that went, while nobody knows what became of it. */
  went: Went | null = null;

  get questions(): readonly QuestionItem[] {
    return this.view?.questions?.questions ?? [];
  }

  answer(question: QuestionItem): Answer | null {
    const said = this.answers.get(question.id);
    if (said !== undefined) return { words: said, assumed: false };
    const assumed = question.assumes?.trim();
    return assumed ? { words: assumed, assumed: true } : null;
  }

  /** The option of `approval` they picked, when it is another than the one in force. */
  pickedOf({ options }: PlanApproval): LeewayOption | null {
    const picked = options.find(({ choice }) => choice === this.picked);
    return picked && !picked.in_force && !picked.blocked ? picked : null;
  }

  leeway(approval: PlanApproval): LeewayField {
    const picked = this.pickedOf(approval);
    const { only_here: onlyHere, ...line } = (picked ?? approval).how_far;
    if (!this.leewayIsOpen) {
      return { line: onlyHere ? { ...line, only_here: onlyHere } : line, options: null };
    }
    const rows = approval.options.map((option) => ({
      choice: option.choice,
      name: option.name,
      says: option.says,
      picked: picked ? option === picked : !!option.in_force,
      blocked: option.blocked ?? null,
    }));
    // The title over the options says already that it is for this plan alone.
    return { line, options: { title: approval.title, rows } };
  }

  /** The questions that must be answered and are not. */
  missing(): readonly QuestionItem[] {
    return this.questions.filter((asked) => asked.required !== false && !this.answer(asked));
  }

  /**
   * Every answer, as `decision.resolve` takes it. An assumption the person left standing goes too:
   * it was on screen as the answer.
   */
  answersToSend(): Record<string, unknown> {
    const answered: Record<string, unknown> = {};
    for (const asked of this.questions) {
      const answer = this.answer(asked);
      if (answer) {
        const yes = asked.type === "bool" ? yesOrNo(answer.words) : null;
        answered[asked.id] = yes ?? answer.words;
      }
    }
    return answered;
  }

  /** Its questions by whether they have an answer. */
  answered(): Breakdown {
    return breakdownOf(
      this.questions.map((asked) => markedAs(this.answer(asked) ? "done" : "not_started")),
    );
  }

  /**
   * How many of its questions are answered, and the texts of the required ones that are not. Empty
   * for a single question: the box has it as its heading.
   */
  answeredLines(): TonedLine[] {
    if (this.questions.length < 2) return [];
    const required = this.missing().map((asked) => caution(`Required: ${asked.text}`));
    const answered = this.answered();
    return [plain(`${doneOf(answered)} of ${totalOf(answered)} answered`), ...required];
  }

  /** Each answer that goes, the assumed ones marked. */
  answersSaid(): TonedLine[] {
    return this.questions.flatMap((asked) => {
      const answer = this.answer(asked);
      if (!answer) return [];
      const mark = answer.assumed ? " (assumed)" : "";
      return [plain(`${asked.text} ${shownAnswer(asked, answer.words)}${mark}`)];
    });
  }

  answersOfThePerson(): string {
    const answered = this.questions.flatMap((asked) => {
      const words = this.answers.get(asked.id);
      return words === undefined ? [] : [`> ${asked.text}\n${shownAnswer(asked, words)}`];
    });
    return answered.join("\n");
  }

  /** Every place of what the decision shows, in the order a person reads them. */
  places(): Place[] {
    const { view } = this;
    if (!view) return [];
    const plan = view.plan;
    const places: [string, string][] = [["overview", "The change"]];
    for (const step of plan?.steps ?? []) places.push([`step:${step.id}`, step.title]);
    for (const path of Object.keys(view.diff_files ?? {}).sort()) {
      places.push([`file:${path}`, path]);
    }
    if (plan?.choices?.length) places.push(["choices", "Choices made for you"]);
    if (plan?.limits.left_out?.length) places.push(["left_out", "Left out"]);
    if (plan?.risks?.length) places.push(["risks", "Risks"]);
    if (view.findings?.length) places.push(["findings", "Findings"]);
    if (this.questions.length > 0) places.push(["questions", "Questions"]);
    return places.map(([id, label]) => ({ id, label, opened: this.opened.has(id) }));
  }

  unopened(): Place[] {
    return this.places().filter((place) => !place.opened);
  }

  /** Whether `answer` has the questions answered as they are now. */
  answersWentWith({ answers }: DecisionResolveParams): boolean {
    return [...this.answers].every(([question, words]) => {
      const went = answers?.[question];
      return went === (typeof went === "boolean" ? yesOrNo(words) : words);
    });
  }

  /**
   * The decision as the daemon has it, unless a later one is here: reads and kept notes are answered
   * in any order. A note it holds is no longer on its way, whatever happened to the answer.
   */
  shows(view: DecisionView) {
    if (this.view && this.view.revision > view.revision) return;
    const mine = (view.notes ?? []).filter((held) => held.mine);
    this.keeping = this.keeping.filter(
      ({ place, text }) => !mine.some((held) => samePlace(held, place) && held.text === text),
    );
    this.view = view;
  }
}

/** The name of the place `part` is in. */
function placeOf(part: Part): string {
  const at = inner(part);
  // by hand: the places of a plan, one of which is called as a state
  switch (at.kind) {
    case "step":
    case "change":
    case "proof":
    case "proof_file":
      return `step:${at.step}`;
    case "changed_file":
      return `file:${at.path}`;
    case "choices":
    case "choice":
      return "choices";
    case "left_out":
      return "left_out";
    case "risks":
      return "risks";
    case "findings":
    case "finding":
      return "findings";
    default:
      return "overview";
  }
}

/**
 * The option the box's own key presses. With words it is the one that sends work back, since it is
 * the one an agent reads them in; without, the one that goes forward. Among several, the
 * recommended one, else the first of the menu.
 */
function mainOption(menu: readonly DecisionMenuEntry[], written: boolean): string | null {
  const first = (back: boolean) => {
    const offered = menu.filter((entry) => entry.offered && (entry.to_node != null) === back);
    return offered.find((entry) => entry.recommended) ?? offered[0];
  };
  return (first(written) ?? first(!written))?.option ?? null;
}

function openMajorFindings(view: DecisionView): readonly FindingView[] {
  return (view.findings ?? []).filter(
    ({ settled, severity }) => !settled && (severity === "major" || severity === "blocking"),
  );
}

/** What the configuration says that differs from what the run froze, in the engine's words. */
function driftLines(drift: ConfigDriftView | null | undefined): TonedLine[] {
  if (!drift) return [];
  const kept = drift.kept ? [drift.kept] : [];
  return [
    drift.heading,
    ...(drift.agent_profiles ?? []).map(formatAgentProfileChange),
    ...kept,
  ].map(plain);
}

function planFitOf({ line, meter, expected }: PlanFitView): PlanFit {
  return { title: "The rest of the plan may not fit in the limit", line, meter, expected };
}

function deadlineSays(deadline: DecisionDeadline, now: number): TonedLine {
  if (deadline.at <= now) return caution("Deadline reached");
  const left = due(deadline.at, now);
  return caution(deadline.takes ? `Answers itself with ${deadline.takes} ${left}` : `Due ${left}`);
}

/** Whose a note is, when it is not the reader's own. */
function writtenBy(name: string): string {
  return `${name} wrote it`;
}

function noteSays(standing: NoteStanding): string {
  // by hand: what to know of a note, in a sentence
  switch (standing.kind) {
    case "kept":
      return standing.by === null ? "" : writtenBy(standing.by);
    case "marked":
      return "";
    case "keeping":
      return "Keeping it…";
    case "not_kept":
      return `Not kept. ${standing.reason}`;
    case "private":
      return "Only here. It does not go with your answer.";
  }
}

function noteRow(place: At, words: string, standing: NoteStanding): KeptNote {
  return {
    part: place.part,
    passage: place.passage ?? null,
    place: placeLabel(place),
    words,
    standing,
    says: noteSays(standing),
    editable: !(standing.kind === "keeping" || (standing.kind === "kept" && standing.by !== null)),
  };
}

// ---- What the run uses.

function unsaidParts(meter: Meter): readonly NamedAmount[] {
  const named = partsOf(meter);
  const ofTheBar = named.filter(({ name }) => name !== "Left" && name !== "Limit");
  const { cost, tokens } = meter.limit;
  const inBoth = !!meter.bar && cost != null && tokens != null;
  return [
    ...(ofTheBar.length > 1 ? ofTheBar : []),
    ...(inBoth ? named.filter(({ name }) => name === "Limit") : []),
  ];
}

// ---- The amount of a grant.

/** How an amount is written, for who may not see the one the engine proposes: only dollars hide. */
export const AN_AMOUNT = LIMITS.cost.example;

/** The amount that goes with what is in the field: one left empty sends what is `proposed`. */
function amountSent(text: string, proposed: string): string {
  return text.trim() || proposed;
}

/** The field of `grant`, with `text` as the person left it. */
function amountFieldOf(grant: GrantProposalView, text: string | null): AmountField {
  const { amount: proposed, choices = [] } = grant;
  const sent = amountSent(text ?? proposed, proposed);
  const tapped = choices.find(({ amount }) => amount === sent);
  return {
    label: "Amount to add",
    text: text ?? proposed,
    proposed,
    choices: choices.map(({ amount }) => ({ amount, chosen: amount === sent })),
    granted: tapped ? grantedOf(grant, tapped) : null,
  };
}

/** Where one amount of `grant` leaves the limit, in the daemon's words. */
function grantedOf(
  { cap, allowed }: GrantProposalView,
  { line, then: meter = null }: { readonly line: string; readonly then?: Meter | null | undefined },
): Granted {
  // For who may not see prices the bar is a share, and says nothing of where it was.
  const bar = meter?.measure === LIMITS[cap].measure ? meter?.bar : null;
  return { line, meter, was: bar && allowed >= 1 && allowed < bar.limit ? allowed : null };
}

/** The limit a person raises by themselves, while `raise_limit` asks. */
interface Limit {
  readonly cap: CapKind;
  readonly node: string | null;
  /** As the person left it. `null` holds what the engine proposes. */
  readonly amount: string | null;
  /** What a grant of it would do. Only a limit in dollars or in tokens has one. */
  readonly preview: GrantProposalView | null;
  /** Why nobody could say it. */
  readonly unread: string | null;
}

function limitOf(cap: CapKind, node: string | null = null, amount: string | null = null): Limit {
  return { cap, node, amount, preview: null, unread: null };
}

/** What the field of the form shows. */
function fieldOf({ preview, amount }: Limit): AmountField {
  if (!preview) {
    const text = amount ?? "";
    return { label: "Amount to add", text, proposed: "", choices: [], granted: null };
  }
  const field = amountFieldOf(preview, amount);
  const { written } = preview;
  if (field.granted || written?.kind !== "grants") return field;
  return { ...field, granted: grantedOf(preview, written) };
}

/** The amount that would be granted. Empty when there is none. */
function sentBy({ preview, amount }: Limit): string {
  return amountSent(amount ?? "", preview?.amount ?? "");
}

/** The daemon worded this amount before anybody wrote it. */
function isWorded(limit: Limit): boolean {
  const { preview } = limit;
  if (!preview) return false;
  const sent = sentBy(limit);
  return sent === preview.amount || !!preview.choices?.some(({ amount }) => amount === sent);
}

/** What the button that grants it says. */
function grantLabel(limit: Limit): string {
  const { choices = [], written } = limit.preview ?? {};
  const sent = sentBy(limit);
  const tapped = choices.find(({ amount }) => amount === sent);
  if (tapped) return tapped.label;
  return written?.kind === "grants" && !isWorded(limit) ? written.label : "Raise limit";
}

/** Whether something of the run has a limit of `cap`: a grant raises one and sets none. */
function canRaise({ usage, sessions }: RunView, cap: CapKind): boolean {
  const { measure } = LIMITS[cap];
  if (measure === null) return true;
  const meters = belongsToRun(cap)
    ? [usage.meter]
    : sessions.map(({ accounting }) => accounting?.meter);
  return meters.some(
    (meter) => meter && (meter.limit[measure] != null || drawnAgainst(meter) === measure),
  );
}

/** The run alone has this limit: no step does. */
function belongsToRun(cap: CapKind): boolean {
  return (RUN_ONLY_CAP_KINDS as readonly CapKind[]).includes(cap);
}

function limitForm(run: RunView, limit: Limit): LimitForm {
  const { cap, node } = limit;
  return {
    caps: CAP_KINDS.filter((kind) => canRaise(run, kind)).map((kind) => ({
      cap: kind,
      label: LIMITS[kind].label,
    })),
    cap,
    nodes: belongsToRun(cap) ? [] : run.route.nodes.map(({ path }) => path),
    node,
    amount: fieldOf(limit),
    placeholder: LIMITS[cap].example,
  };
}

// ---- Confirming.

type Asking =
  | { readonly kind: "answer"; readonly decision: string; readonly option: string }
  | { readonly kind: "act"; readonly act: RunAct };

/** Another model than the one a session had, as it was when its confirmation opened. */
interface NextPick {
  readonly stoppedOn: StoppedSessionView;
  readonly pick: ModelPick;
  /** `GPT 6.2 Sol · Medium`. */
  readonly name: string;
}

/** How far a pick reaches, as a person reads it before they sign. */
function reaches({ stoppedOn, name }: NextPick): TonedLine {
  return plain(
    stoppedOn.review_role == null
      ? `This run uses ${name} from this step on.`
      : `Only the reviewer ${stoppedOn.review_role} uses ${name}, in this run.`,
  );
}

function sameSession(a: StoppedSessionView, b: StoppedSessionView): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Where a person goes on from: the question about a step that failed, or the whole run, for a reason.
 * The same session can stop twice, the second time because its account ran out, so what was read
 * about the models at one stop is asked again at the next.
 */
function stopOf(decision: string | null, reason: StopReason | null | undefined): string {
  return decision ?? JSON.stringify(reason ?? null);
}

function readModels(refresh: Refresh | null): Reaction {
  return refresh === null ? NOTHING : send({ kind: "read_models", refresh });
}

/** Asks who ran out of quota, what each provider has and which of them start. */
function askForModels(next: NextModel): Reaction {
  return all(readModels(next.shown()), send({ kind: "read_providers" }));
}

/** What was signed. The person sees it as it was until the box goes on. */
interface Signed {
  readonly it: Confirmation;
  /** The words that went with an interrupt, which the box holds until the daemon answers. */
  readonly words: Outgoing | null;
  /**
   * The revision the daemon left the run at, once it did it. The box waits for a thread as new, because an
   * older one would give back the box of before.
   */
  left: number | null;
}

/** An open confirmation. */
interface Confirming {
  readonly asks: Asking;
  /** When the last thing it says appeared. */
  since: number;
  /** The revision of the run an act was opened on, when it stands for one. */
  readonly openedOn: number | null;
  /**
   * The read of what it would do, while it is on its way: the decision with the words that go, or
   * the preview of a grant.
   */
  waitsFor: Ticket | null;
  /** What that read brought. An answer stands for the revision of the run it was read at. */
  shown: DecisionView | null;
  /** What the person chose, by `offerOf`. */
  chose: string | null;
  /** Why it has to be read again, whatever revision the run held here is at. */
  outdated: string | null;
  accepted: boolean;
  signed: Signed | null;
  refused: string | null;
  limit: Limit;
  /** The model a resume or a retry goes on with. `null` keeps the one the session had. */
  readonly with: NextPick | null;
}

/**
 * Whether what it does depends on how the run stands, so that a run that moved has to be read again.
 * To stop a run means the same whatever it did since.
 */
function standsForARevision(act: RunAct): boolean {
  switch (act.kind) {
    case "resume":
    case "resume_from_checkpoint":
    case "delete":
    case "start_over":
      return true;
    case "interrupt":
    case "stop":
    case "close":
    case "raise_limit":
      return false;
  }
}

function confirmingOf(
  asks: Asking,
  revision: number | null,
  now: number,
  goesOnWith: NextPick | null = null,
): Confirming {
  return {
    asks,
    since: now,
    openedOn: asks.kind === "act" && standsForARevision(asks.act) ? revision : null,
    waitsFor: null,
    shown: null,
    chose: null,
    outdated: null,
    accepted: false,
    signed: null,
    refused: null,
    limit: limitOf("wall_time"),
    with: goesOnWith,
  };
}

/**
 * The revision of the run it stands for. `null` for an act that stands for none, and for an answer
 * until its decision is read.
 */
function revisionOf({ shown, openedOn }: Confirming): number | null {
  return shown?.revision ?? openedOn;
}

function raisesALimit({ asks }: Confirming): boolean {
  return asks.kind === "act" && asks.act.kind === "raise_limit";
}

/**
 * What it would do is not known: an answer whose decision was not read with the words that go, or a
 * grant whose amount nobody worded yet.
 */
function isUnread(open: Confirming): boolean {
  const { asks, shown, waitsFor, limit } = open;
  if (asks.kind === "answer") return shown === null;
  if (!raisesALimit(open) || LIMITS[limit.cap].measure === null) return false;
  return waitsFor !== null || limit.preview === null;
}

/** It was read at a later revision than the run `held` here. */
function waitsForItsRun(open: Confirming, held: RunView | null): boolean {
  const revision = revisionOf(open);
  return revision !== null && (held === null || revision > held.revision);
}

/** The run `held` here went past the revision it stands for. */
function isOutrun(open: Confirming, held: RunView | null): boolean {
  const revision = revisionOf(open);
  return revision !== null && held !== null && revision < held.revision;
}

/**
 * What an option offers, apart from what the words of a person do: another note or another amount
 * moves that and nothing else.
 */
function offerOf(view: DecisionView | null | undefined, option: string): string | null {
  const entry = view?.menu.find((held) => held.option === option);
  if (!view || !entry) return null;
  const grant = entry.grant && { ...entry.grant, written: null };
  return JSON.stringify([
    { ...entry, note_routing: null, grant },
    view.config_drift ?? null,
    approvedBy(view, option),
  ]);
}

/** What `view` says of a yes, when `option` is one. */
function approvedBy({ approval }: DecisionView, option: string): PlanApproval | null {
  return approval?.yes.includes(option) ? approval : null;
}

/** The whole line. */
export function howFarSays({ before, opens, after, only_here }: HowFar): string {
  return `${before}${opens}${after}${only_here ?? ""}`;
}

/** What `retry` does: the step again, or the checks that failed before it started. */
function whatARetryRepeats(view: DecisionView): string {
  return view.about_the_checks
    ? "Repeats the checks on the same commit. They can fail again."
    : `Repeats ${view.node} on the same commit. It can fail again.`;
}

/**
 * Whether `entry` starts the step the decision is about and no other, which the box says already.
 * A decision about the checks that failed before a step is not about that step.
 */
function repeatsItsStep(view: DecisionView, entry: DecisionMenuEntry): boolean {
  const [next, ...others] = entry.next_nodes ?? [];
  return next === view.node && others.length === 0 && !view.about_the_checks;
}

/** The step `entry` leads to, for the arrow of its button. */
function leadsTo(view: DecisionView, entry: DecisionMenuEntry): Button["to"] {
  if (entry.to_node != null) {
    return { node: entry.to_node, direction: view.kind === "questions" ? "forward" : "return" };
  }
  const node = entry.next_nodes?.[0];
  if (!node || repeatsItsStep(view, entry)) return null;
  return { node, direction: "forward" };
}

/** A plan with several ways back needs each option's own name. */
function returnWithNote(view: DecisionView): string | null {
  return view.approval && view.menu.filter((entry) => entry.to_node != null).length === 1
    ? "Request changes"
    : null;
}

/** How many more times an option sends work back, when its workflow limits it. */
function whatIsLeft({ next_round: next, max_rounds: most }: DecisionMenuEntry): string {
  if (next == null || most == null) return "";
  if (next >= most) return " You cannot send it back again after this.";
  return ` You can send it back ${counted(most - next, "more time", "more times")} after this.`;
}

/** What an option does to the run. `adds` is the amount that a grant adds. */
function whatFollows(
  view: DecisionView,
  entry: DecisionMenuEntry,
  run: RunView,
  adds: string | null,
): TonedLine[] {
  const lines: TonedLine[] = [];
  const failure = view.kind === "failure";
  const isStopped = run.status === "stopped";
  const retries = failure && entry.option === RETRY;
  if (retries) {
    lines.push(
      plain(
        isStopped
          ? "Retry records your choice. The run stays stopped until you resume on this commit."
          : whatARetryRepeats(view),
      ),
    );
  } else if ((failure || view.kind === "cap") && entry.option === "stop") {
    const stops = "Stops this run and keeps it in its history.";
    lines.push(plain(isStopped ? "The run stays stopped." : stops));
  } else if (failure && entry.option === "rebind") {
    lines.push(plain(`Repeats ${view.node} with what the configuration says when you sign.`));
    lines.push(...driftLines(view.config_drift));
  } else if (view.kind === "outside_plan" || view.kind === "contest") {
    lines.push(plain(view.question));
    lines.push(plain("The agent receives your answer when the step resumes."));
  }
  if (entry.grant && adds !== null) {
    const { cap, node } = entry.grant;
    lines.push(plain(`Adds ${adds} to the limit of ${CAP_NOUNS[cap]} of ${node ?? "the run"}.`));
  }
  if (entry.to_node != null) {
    lines.push(plain(`Goes back to ${entry.to_node}.${whatIsLeft(entry)}`));
  } else if (entry.next_nodes?.length && !(failure && repeatsItsStep(view, entry))) {
    const count = entry.next_task_count;
    const steps = count == null ? "" : ` (${counted(count, "step", "steps")})`;
    lines.push(plain(`Goes on to ${entry.next_nodes.join(", ")}${steps}.`));
  }
  if (entry.leaves_undone != null) lines.push(plain(entry.leaves_undone));
  const settled = Object.entries(entry.settles_findings ?? {}).sort(([a], [b]) => (a < b ? -1 : 1));
  if (settled.length > 0) {
    lines.push(
      plain(`Settles findings: ${settled.map(([kind, count]) => `${count} ${kind}`).join(", ")}.`),
    );
  }
  // An amount that is refused grants nothing, and the button says why.
  if (lines.length === 0 && !entry.grant) lines.push(plain("Records your answer on this run."));
  if (isStopped && !retries && entry.option !== "stop") {
    lines.push(plain("The run stays stopped until somebody resumes it."));
  }
  return lines;
}

function signs({ workflow, id }: RunView, revision: number | null): string {
  const at = revision === null ? "" : ` · revision ${revision}`;
  return `${workflow} · ${shortRunId(id)}${at}`;
}

/**
 * Every note that goes with the answer. The daemon says where each one goes, so it names a place once
 * for each person who left a note there.
 */
function notesGoing(
  entry: DecisionMenuEntry,
  view: DecisionView,
  text: string | null,
  sent: readonly PartNote[],
): NoteGoing[] {
  const routes = entry.note_routing ?? [];
  const places = routes.filter((to, at) => at === routes.findIndex((said) => samePlace(said, to)));
  return places.flatMap((to) => {
    if (to.part.kind === "decision") return [noteGoing(to, null, text ?? "")];
    const isHere = (note: At) => samePlace(note, to);
    const mine = sent.find(isHere);
    // What the reader sends takes the place of what they kept there.
    const kept = (view.notes ?? []).filter((note) => isHere(note) && !(note.mine && mine));
    return [
      ...kept.map((note) => noteGoing(to, note.mine ? null : note.author, note.text)),
      ...(mine ? [noteGoing(to, null, mine.text)] : []),
    ];
  });
}

/** `by` wrote it, or the reader did. */
function noteGoing(to: NoteDestination, by: string | null, words: string): NoteGoing {
  const nobody =
    to.target_name == null || to.target_kind === "no_session" || to.target_kind === "none";
  const step = `${to.target_kind === "task" ? "step " : ""}${to.target_name}`;
  const whose = by === null ? "" : `${writtenBy(by)}. `;
  return {
    place: placeLabel(to),
    words,
    goes: nobody ? caution(`${whose}Reaches nobody.`) : plain(`${whose}Goes to ${step}.`),
    warning: to.builder_cannot_edit_proof
      ? "The builder cannot edit a proof. Adjust the plan to change it."
      : null,
  };
}

function waitsForAWorker(run: RunView): boolean {
  return !isFinal(run) && run.worker_recovery?.resumed_worker === "pending";
}

function isFinal(run: RunView): boolean {
  return run.status === "finished" || run.status === "closed";
}

// ---- The side chat.

/**
 * Who wrote the answer of `exchange`, when it is not the model that answers `chat` now:
 * `Haiku 5.5 → Opus 4.8 (flagged request)` where the CLI put another one in its place, and
 * `Haiku 5.5` where the chat answers with another one since then.
 */
function writtenIn(chat: SideChat, exchange: SideChatExchange): string | null {
  if (exchange.stand_in) return plainFigure(figureOfStandIn(exchange.stand_in, null));
  const asked = exchange.answer === "" ? null : (exchange.model_name ?? null);
  return asked === chat.answered_by ? null : asked;
}

function chatCostOf({ answered_by: answeredBy, day, spent }: SideChat): ChatCost | null {
  if (!answeredBy) return null;
  const amount = day ? `${day.amount} today` : spent.tokens > 0 ? usedSays(spent) : null;
  const heard = day ? `${day.reader} today` : amount;
  return {
    answeredBy,
    amount,
    level: day?.level ?? "clear",
    bar: day?.bar ?? null,
    reader: [answeredBy, ...(heard ? [heard] : [])].join(", "),
  };
}

function canAskAgain({ state }: SideChatExchange): boolean {
  return state.kind === "failed" || state.kind === "stopped";
}

/** A question on its way to the daemon. */
interface Asked {
  readonly question: string;
  /** The place it is about, when the person quoted one. */
  readonly place: Quoted | null;
  readonly about: RunReference | null;
  /** The last exchange there was when it went. */
  readonly after: number;
  /** The connection dropped with it on its way, so only the chat says whether it arrived. */
  lost: boolean;
}

/** The last exchange of a chat. No id is below 0. */
function newestIn(chat: SideChat | null): number {
  return chat?.exchanges.at(-1)?.id ?? -1;
}

/** The agent a message went to, and the key the thread gives back. */
interface SentTo {
  readonly session: string;
  readonly key: string;
}

/** A message on its way, or one that did not arrive. */
interface Outgoing {
  readonly ticket: Ticket;
  /** Whom it was for, by `keyOf`. */
  readonly to: string;
  /** `null` for words nobody sent. */
  readonly sent: SentTo | null;
  readonly addressed: string;
  readonly text: string;
  state: MessageState;
}

/** A run asked for with `request`, by the key the daemon knows it by. */
interface SentStart {
  readonly request: string;
  readonly key: string;
}

export class RunWindow {
  private link: Link = { kind: "online" };
  /** On screen. A hidden window asks for nothing and waits for nothing. */
  private open = false;
  private held: RunView | null = null;
  private readonly runReading = new Reading();
  private thread_: RunThread | null = null;
  private readonly threadReading = new Reading();
  /** Why the run and its thread could not be read. Each failure stands until that one is read. */
  private readonly unread: { run: ProtocolError | null; thread: ProtocolError | null } = {
    run: null,
    thread: null,
  };
  private readonly desks = new Map<string, Desk>();
  private readonly drafts = new Map<string, Draft>();
  /** Whom the person chose to write to, by `keyOf`. `null` takes the first addressee. */
  private chosen: string | null = null;
  private outgoing_: Outgoing[] = [];
  private confirming: Confirming | null = null;
  /** The withheld option somebody pressed, while the daemon says whether it is still so. */
  private askedAgain: { readonly ticket: Ticket; readonly option: string } | null = null;
  /** A run that follows this one is on its way. */
  private startsAFollowUp = false;
  /** The last one was refused, and New run asks for what it lacked. */
  private followUpRefused = false;
  /** The start the daemon did not answer for, so the same request again starts no second run. */
  private unansweredStart: SentStart | null = null;
  /** What the last act did, until the next one. */
  private done: readonly TonedLine[] = [];
  private readonly listening = new Map<string, Listening>();
  /** The model each session that stopped goes on with, and the stop its lists were asked at. */
  private nextModels: readonly { askedAt: string; readonly next: NextModel }[] = [];
  private tickets = 0;

  private usageOpen = false;
  /** What is left of the plans. `null` until the daemon says it. */
  private quotas: ProviderQuotasView | null = null;
  /** A `provider.quotas` is on its way. */
  private quotasWait = false;

  private chatOpen = false;
  private chat: SideChat | null = null;
  /** A `side_chat.get` is on its way. */
  private chatWaits = false;
  /** The run is at another moment since the chat was last asked for. */
  private chatOfAnEarlierMoment = false;
  private asked: Asked | null = null;
  private chatText = "";
  private chatAbout: Quoted | null = null;
  private chatProblem: ProtocolError | null = null;
  /** What became of the draft of an exchange, by its id. */
  private readonly used = new Map<number, string>();

  /**
   * The window of `run`, with nothing read. The messages and the starts it sends are named after
   * `sendsAs`, which no other window uses.
   */
  constructor(
    readonly id: string,
    readonly role: Role,
    private readonly sendsAs: string,
  ) {}

  // What the person does.

  /** Takes what a person does at `now`. An act the window does not offer changes nothing. */
  act(action: Action, now: number): Reaction {
    const reaction = this.take(action, now);
    return { ...reaction, toTheEnd: reaction.send.some(({ kind }) => GO_TO_THE_RUN.has(kind)) };
  }

  private take(action: Action, now: number): Reaction {
    switch (action.kind) {
      case "open":
        return this.show();
      case "leave":
        this.open = false;
        this.backToTheBox();
        // The pane stays as the person left it, and nothing waits meanwhile.
        this.chatWaits = false;
        this.usageOpen = false;
        return NOTHING;
      case "go_to":
        // Its address can open the window before the thread says who answers what.
        this.backToTheBox();
        this.chosen = keyOf({ kind: "decision", decision: action.decision });
        return this.theBoxShows();
      case "write_to":
        return this.writeTo(action.to);
      case "address_message": {
        const current = this.addressee();
        if (!current || !isAnAgent(current.to) || this.confirming) return NOTHING;
        if (action.audience === "side_chat" && !this.may("side_chat.ask")) return NOTHING;
        const draft = this.draftInTheBox();
        if (draft) draft.audience = action.audience;
        return focus("text");
      }
      case "write": {
        const draft = this.confirming ? null : this.draftInTheBox();
        if (draft) draft.text = action.text;
        return NOTHING;
      }
      case "quote":
        return this.quote(action.place);
      case "note":
        return this.leaveNote(action.place, action.text);
      case "drop_quote": {
        const draft = this.confirming ? null : this.draftInTheBox();
        if (draft) draft.quote = null;
        return focus("text");
      }
      case "keep_note":
        return this.keepNote();
      case "open_note":
        return this.openNote(action.note);
      case "remove_note":
        return this.removeNote(action.note);
      case "answer_question":
        return this.answerQuestion(action.decision, action.question, action.answer);
      case "set_amount":
        return this.setAmount(action.amount);
      case "leeway":
        return this.leewayAct(action.act);
      case "press":
        return this.press(action.press, now);
      case "pick":
        return this.pick(action.item, now);
      case "model":
        return this.modelAct(action.act);
      case "resume_from_checkpoint":
        return this.askTo({ kind: "resume_from_checkpoint" }, now);
      case "set_limit":
        return this.setLimit(action.cap, action.node);
      case "accept":
        if (this.confirming) this.confirming.accepted = action.on;
        return NOTHING;
      case "confirm":
        return this.confirm(now);
      case "back":
        return this.backToTheBox() ? focus("text") : NOTHING;
      case "read_again":
        return this.readAgain(now);
      case "send_again":
        return this.sendAgain(action.ticket);
      case "take_back":
        return this.takeBack(action.ticket);
      case "opened": {
        const place = placeOf(action.part);
        const shows = this.answerable().filter((one) => this.isAbout(one, action.document));
        return all(...shows.map((decision) => this.markOpened(decision, place)));
      }
      case "listen_to": {
        const listening = this.listening.get(action.session) ?? new Listening();
        this.listening.set(action.session, listening);
        listening.open = true;
        listening.heardAt = now;
        return this.readVoice(action.session);
      }
      case "stop_listening": {
        const listening = this.listening.get(action.session);
        if (listening) {
          listening.open = false;
          listening.isRead = false;
        }
        return NOTHING;
      }
      case "read_further_back": {
        const listening = this.listening.get(action.session);
        if (!listening?.earlier || listening.readsEarlier) return NOTHING;
        listening.readsEarlier = true;
        const params = { run_id: this.id, session_id: action.session, before: listening.earlier };
        return send({ kind: "read_voice", params });
      }
      case "chat":
        return this.chatAct(action.act);
      case "usage":
        return this.usageAct(action.act, now);
    }
  }

  /**
   * Time goes by. A screen calls it about once a second while the window is open: a session that
   * works and went silent is read again.
   */
  tick(now: number): Reaction {
    return this.readTheSilent(now);
  }

  private pick(item: MenuAct, now: number): Reaction {
    if (!this.menu().some((offered) => offered.does === item) || this.link.kind !== "online") {
      return NOTHING;
    }
    this.closeThePicker();
    switch (item) {
      case "refresh_pull_request":
        return send({ kind: "sync", params: { ...this.thisRun(), return_after_commit: true } });
      case "raise_limit":
      case "stop":
      case "close":
      case "delete":
        return this.askTo({ kind: item }, now);
      default:
        return NOTHING;
    }
  }

  // What the daemon answers.

  /**
   * The run as it is: `run.get`, `run.sync`, or a change pushed on its topic. One older than the run
   * held is dropped. Another of the same revision takes its place, since the state of a pull request
   * moves without a revision.
   */
  runRead(run: RunView, now: number): Reaction {
    const again = this.runReading.done() ? this.readRun() : NOTHING;
    const before = this.held;
    if (before && isOlder(run, before)) return again;
    const same = before !== null && JSON.stringify(before) === JSON.stringify(run);
    // It says what the run went on with, and the run is over.
    if (before && !isFinal(before) && isFinal(run)) this.done = [];
    this.held = run;
    this.unread.run = null;
    if (same) return again;
    let decisions = NOTHING;
    if (before?.revision !== run.revision) {
      this.theRunMoved(now);
      decisions = all(this.readDecisions(), this.askAfterAnswers());
    }
    return all(again, decisions, this.readThread(), this.readTheSilent(now));
  }

  /** The run could not be read. What is on screen stays. */
  runUnread(error: ProtocolError): Reaction {
    this.unread.run = error;
    return this.runReading.done() ? this.readRun() : NOTHING;
  }

  /**
   * The thread as it is, by the same rule as `runRead`: the words of an agent change without a
   * revision too.
   */
  threadRead(thread: RunThread): Reaction {
    const again = this.threadReading.done() ? this.readThread() : NOTHING;
    const before = this.thread_;
    if (before && thread.revision < before.revision) return again;
    this.unread.thread = null;
    this.thread_ = thread;
    const goesOn = this.goOnOnceTold();
    this.draftsFollowTheirAddressee();
    this.aDecisionTakesAnEmptyBox(before);
    this.messagesArrive();
    return all(
      again,
      goesOn,
      this.readUnreadDecisions(),
      this.theBoxShows(),
      this.theChatFollowsTheMoment(before),
    );
  }

  threadUnread(error: ProtocolError): Reaction {
    this.unread.thread = error;
    const again = this.threadReading.done() ? this.readThread() : NOTHING;
    return all(again, this.goOnOnceTold());
  }

  linked(link: Link): Reaction {
    const back = link.kind === "online" && this.link.kind !== "online";
    if (link.kind !== "online") this.theLinkDropped();
    this.link = link;
    if (!back) return NOTHING;
    // An answer to what was asked before the link dropped never comes.
    this.runReading.forget();
    this.threadReading.forget();
    for (const desk of this.desks.values()) {
      desk.reading.forget();
      desk.asked = null;
    }
    for (const listening of this.listening.values()) {
      listening.reading.forget();
      listening.readsEarlier = false;
    }
    this.chatWaits = false;
    this.quotasWait = false;
    if (this.asked) this.asked.lost = true;
    return this.show();
  }

  // What the header says.

  /** The top of the window at `now`, or `null` until the run arrives. */
  header(now: number): Header | null {
    const run = this.held;
    if (!run) return null;
    const lines: TonedLine[] = [];
    const link = this.linkState();
    if (link) lines.push(link);
    const unread = this.unreadLine();
    if (unread) lines.push(unread);
    if (waitsForAWorker(run)) {
      lines.push(caution(`Worker ${run.worker_recovery?.lost_worker} lost; checkpoint ready`));
    }
    const standing = this.standing(run);
    return {
      title: (run.request ?? "").trim().split("\n")[0] || run.workflow,
      standing,
      says: this.says(standing, now),
      calm: this.calm(standing, now),
      menu: this.menu(),
      lines,
      offersCheckpoint: this.allows({ kind: "resume_from_checkpoint" }),
    };
  }

  /** A person reads one run, so its thread has no name of its own here. */
  private unreadLine(): TonedLine | null {
    const error = this.unread.run ?? this.unread.thread;
    return error && bad(unreadSays("the run", error));
  }

  /** The line of the header that says why there is no thread, while there is none to show. */
  get untold(): TonedLine | null {
    return this.held && !this.thread ? this.unreadLine() : null;
  }

  private standing(run: RunView): Standing {
    const { status } = run;
    // by hand: the standing of a run is its status, and who must answer while it waits
    switch (status) {
      case "stopped":
      case "closed":
        return status;
      case "finished":
        // by hand: a standing of the window, whose word is in its table
        return run.outcome === "no_changes" ? "finished_without_changes" : "delivered";
      case "running":
      case "waiting":
      case "held":
        if (watchingPullRequest(run)) return "watching_pull_request";
        if (run.decisions.some(({ open, id }) => open && this.mayAnswer(id))) return "needs_you";
        // by hand: a standing of the window, whose word is in its table
        if (status === "held") return "resumes_later";
        return status === "waiting" && !this.isAheadOfItsThread(run)
          ? "waiting_for_approver"
          : "running";
    }
  }

  /**
   * Whether the thread still tells an earlier `run`. The thread says who may answer, so until it
   * comes nobody knows whether the reader is the one a decision waits for.
   */
  private isAheadOfItsThread(run: RunView): boolean {
    return this.thread_ !== null && this.thread_.revision < run.revision;
  }

  private says(standing: Standing, now: number): string {
    const at = this.thread_?.outlook.at;
    return standing === "resumes_later" && at != null ? resumes(at, now) : standingSays(standing);
  }

  private calm(standing: Standing, now: number): string {
    const outlook = this.thread_?.outlook;
    if (!outlook) return "";
    // The standing says when.
    if (standing === "resumes_later" && outlook.at != null) return "";
    if (outlook.at != null) return `${outlook.text} ${due(outlook.at, now)}`;
    return outlook.text === standingSays(standing) ? "" : outlook.text;
  }

  /** Every act on the run the reader may take, in the order the menu shows them. */
  menu(): readonly MenuItem[] {
    const run = this.held;
    if (!run) return [];
    const acts: [MenuAct, string, boolean][] = [
      ["refresh_pull_request", "Refresh pull request", !!run.pull_request && this.may("run.sync")],
      ["raise_limit", "Raise a limit…", this.allows({ kind: "raise_limit" })],
      ["stop", "Stop run…", this.allows({ kind: "stop" })],
      ["close", "Close run…", this.allows({ kind: "close" })],
      ["delete", "Delete run…", this.allows({ kind: "delete" })],
      ["open_workflow", "Open workflow", true],
      ["copy_link", "Copy link", true],
      ["copy_run_id", "Copy run id", true],
      ["compare_in_health", "Compare in Health", true],
    ];
    return acts.flatMap(([does, label, offered]) => (offered ? [{ does, label }] : []));
  }

  // What the run uses.

  private usageAct(act: UsageAct, now: number): Reaction {
    switch (act) {
      case "open":
        if (!this.held?.usage.meter) return NOTHING;
        this.usageOpen = true;
        return this.readThePlans();
      case "close":
        this.usageOpen = false;
        return NOTHING;
      case "raise_the_limit":
        return this.raisesTheLimit() ? this.raiseTheLimitOfTheRun(now) : NOTHING;
      case "open_record":
        this.usageOpen = false;
        return { ...NOTHING, open: { kind: "usage" } };
    }
  }

  /**
   * Asks for what is left of the plans while the card is open: first what the daemon holds, then
   * what it reads again where that is old.
   */
  private readThePlans(): Reaction {
    const shows = this.open && this.usageOpen && this.link.kind === "online";
    if (!shows || this.quotasWait) return NOTHING;
    this.quotasWait = true;
    const refresh = this.quotas === null ? "never" : "when_old";
    const project = this.held?.project;
    return send({
      kind: "read_quotas",
      refresh,
      params: { ...(project ? { project } : {}), refresh },
    });
  }

  /** What is left of the plans, as `refresh` asked for it. */
  quotasRead(refresh: Refresh, quotas: ProviderQuotasView): Reaction {
    this.quotas = quotas;
    this.quotasWait = false;
    return refresh === "never" ? this.readThePlans() : NOTHING;
  }

  /**
   * Nobody said what is left of the plans. The card stays with what it had: the run goes on whether
   * they are known or not.
   */
  quotasUnread(): Reaction {
    this.quotasWait = false;
    return NOTHING;
  }

  /** Whether the run has a limit in dollars or in tokens, and the reader may add to it. */
  private raisesTheLimit(): boolean {
    const limited = this.held !== null && closestLimit(this.held) !== null;
    return limited && this.link.kind === "online" && this.allows({ kind: "raise_limit" });
  }

  /** The card of the run's meter. `null` while it is closed. */
  usageCard(now: number): UsageCard | null {
    const run = this.usageOpen ? this.held : null;
    const meter = run?.usage.meter;
    if (!run || !meter) return null;
    return {
      meter,
      parts: unsaidParts(meter),
      models: byModel(run.usage.models),
      // A window that has not come takes no room, nor one that starts again while the card is open.
      plans: this.quotas ? planWindows(run, this.quotas, now) : [],
      whoPays: whoPays(run.usage),
      raisesTheLimit: this.raisesTheLimit(),
    };
  }

  /**
   * What the row of a step says it cost. An agent that works against a limit of its own says how
   * close it is, so of several at once the one that runs away is seen.
   */
  stepAmount(entry: ThreadEntryBody): StepAmount | null {
    if (entry.kind !== "step") return null;
    const last = entry.state.kind === "running" ? entry.sessions.at(-1) : undefined;
    const session = this.held?.sessions.find(({ id }) => id === last);
    const meter = session?.accounting?.meter;
    if (meter?.bar) return { kind: "of_its_limit", meter };
    return entry.cost ? { kind: "cost", says: entry.cost } : null;
  }

  // The thread.

  get run(): RunView | null {
    return this.held;
  }

  /**
   * The thread as the daemon words it, with the rows its screen kept, see `rowsKept.ts`. `waiting`
   * and `outgoing` add what only this window knows.
   */
  get thread(): RunThread | null {
    return this.thread_;
  }

  /**
   * The open decisions that are not in the box, in the thread's order. Each is a row that says what
   * it asks, with `ANSWER` where the reader can.
   */
  waiting(): readonly WaitingDecision[] {
    const inTheBox = this.decisionInTheBox();
    const answerable = this.answerable();
    return this.entries.flatMap(({ body }) => {
      if (body.kind !== "decision" || body.state.kind !== "open") return [];
      const { decision, question, detail, caution = null } = body;
      if (decision === inTheBox) return [];
      const notInThePlan = body.not_in_the_plan ?? null;
      const mayAnswer = answerable.includes(decision);
      return { decision, question, detail, caution, notInThePlan, answerable: mayAnswer };
    });
  }

  /**
   * The entry a long thread starts at: what the decision in the box is about, the failure, the
   * outcome. `null` starts at the tail.
   */
  startsAt(): string | null {
    const run = this.held;
    if (!run) return null;
    const entries = this.entries;
    if (isFinal(run)) return entries.findLast(({ body }) => body.kind === "outcome")?.id ?? null;
    const decision = this.decisionInTheBox();
    const summary = run.decisions.find((held) => held.id === decision);
    if (!summary) return null;
    const failed = entries.findLast(
      ({ body }) =>
        (body.kind === "step" && body.node === summary.node) ||
        (body.kind === "checks" && body.failed > 0),
    );
    // The question comes after the card it is about, and it is the card that has to be read.
    const card = entries.findLast(
      ({ body }) => (body.kind === "plan" || body.kind === "changes") && body.decision === decision,
    );
    const question = entries.findLast(
      ({ body }) => body.kind === "decision" && body.decision === decision,
    );
    const failure = summary.kind === "failure" || summary.kind === "cap";
    return ((failure ? failed : undefined) ?? card ?? question)?.id ?? null;
  }

  /** The entry a stop of the rail goes to: the last one of its step, which another may hold. */
  entryOf(step: string): string | null {
    const rows = this.entries.flatMap((entry) => [...insideOf(entry), entry]);
    const last = rows.findLast(({ body }) => {
      switch (body.kind) {
        case "step":
        case "plan":
        case "decision":
          return body.node === step;
        case "checks":
          return body.nodes?.includes(step);
        default:
          return false;
      }
    });
    return last?.id ?? null;
  }

  /** The row of the thread that shows `entry`: its own, or the one that holds it. */
  rowOf(entry: string): ThreadEntry | null {
    const holds = (row: ThreadEntry) =>
      row.id === entry || insideOf(row).some(({ id }) => id === entry);
    return this.entries.find(holds) ?? null;
  }

  // What the parts share.

  private show(): Reaction {
    this.open = true;
    return all(
      this.readRun(),
      this.readThread(),
      this.readDecisions(),
      this.askAfterAnswers(),
      ...this.sessionsListenedTo().map((session) => this.readVoice(session)),
      this.askForModelsAgain(),
      this.chatWakes(),
      this.readThePlans(),
    );
  }

  /**
   * What follows from what the box shows now: the places of its decision count as opened, and a
   * session that stopped asks what it can go on with.
   */
  private theBoxShows(): Reaction {
    return all(this.markWhatTheBoxShows(), this.followTheStops());
  }

  private readRun(): Reaction {
    return this.runReading.ask() ? send({ kind: "read_run", params: this.thisRun() }) : NOTHING;
  }

  private readThread(): Reaction {
    if (!this.open || !this.threadReading.ask()) return NOTHING;
    return send({ kind: "read_thread", params: this.thisRun() });
  }

  private thisRun(): RunIdParams {
    return { run_id: this.id };
  }

  private ticket(): Ticket {
    this.tickets += 1;
    return this.tickets;
  }

  /** What the daemon knows `ticket` by, so that a request sent again is done once. */
  private keyFor(ticket: Ticket): string {
    return `${this.sendsAs}-${ticket}`;
  }

  private may(method: ActMethod): boolean {
    return hasMinimumRole(this.role, LEAST_ROLE[method]);
  }

  private get entries(): readonly ThreadEntry[] {
    return this.thread_?.entries ?? [];
  }

  /** Each round of the plan the thread has, in its order. */
  private get plans() {
    return this.entries.flatMap(({ body }) => (body.kind === "plan" ? [body] : []));
  }

  private get addressees(): readonly Addressee[] {
    return this.thread_?.addressees ?? [];
  }

  /** The open decisions the daemon lets the reader answer, in its order. */
  private answerable(): readonly string[] {
    return this.addressees.flatMap(({ to }) => (to.kind === "decision" ? [to.decision] : []));
  }

  /** Whether the reader can answer it. Before the thread arrives the run's own word counts. */
  private mayAnswer(decision: string): boolean {
    if (this.thread_) return this.answerable().includes(decision);
    return this.held?.decisions.find((held) => held.id === decision)?.can_resolve === true;
  }

  private questionOf(decision: string): string {
    const body = this.decisionEntry(decision);
    return body?.question ?? this.desks.get(decision)?.view?.question ?? "";
  }

  private decisionEntry(decision: string) {
    for (const { body } of this.entries) {
      if (body.kind === "decision" && body.decision === decision) return body;
    }
    return null;
  }

  /** What keeps the screen from the run, for the header, which somebody who only reads has too. */
  private linkState(): TonedLine | null {
    switch (this.link.kind) {
      case "online":
        return null;
      case "offline":
        return caution("Disconnected");
      case "resyncing":
        return caution("Reconnected. Catching up with the run.");
      case "maintenance":
        return caution(`Yunta is in maintenance: ${this.link.reason}`);
    }
  }

  /** The same where a person writes or signs, with what becomes of their words. */
  private linkLine(): TonedLine | null {
    const state = this.linkState();
    switch (this.link.kind) {
      case "offline":
        return caution("Disconnected. What you wrote stays here until you reconnect.");
      case "maintenance":
        return state && caution(`${state.text} What you wrote stays here.`);
      default:
        return state;
    }
  }

  // The box.

  writingBox(now: number): WritingBox {
    const confirmation = this.confirmation(now);
    if (confirmation) return confirmation;
    const run = this.held;
    if (!run || !this.thread_) return { kind: "reading" };
    const to = this.addressee();
    if (to) return this.writing(run, to, now);
    return { kind: "read_only", says: this.nobodyListens(run) };
  }

  /** Why what the reader writes has nobody to go to. */
  private nobodyListens(run: RunView): string {
    const isAhead = this.isAheadOfItsThread(run);
    if (watchingPullRequest(run)) {
      return "Yunta checks the pull request automatically. No answer is needed here.";
    }
    if (!isAhead && run.decisions.some((decision) => decision.open)) {
      return "You can read this run. An approver answers it.";
    }
    const goesOn = isAhead || isLive(run.status);
    return goesOn && this.may("session.steer") ? NOBODY_WORKS : "You can read this run.";
  }

  private writing(run: RunView, to: Addressee, now: number): Writing {
    const draft = this.drafts.get(keyOf(to.to));
    const off = this.linkLine();
    const buttons = this.buttons(run, to);
    const decision = to.to.kind === "decision" ? to.to.decision : null;
    const desk = decision ? this.desks.get(decision) : null;
    const approval = desk?.view?.approval;
    const stopped = to.to.kind === "next_run" && run.status === "stopped";
    const recipients = this.addressees.map((listed) => ({
      id: keyOf(listed.to),
      to: listed.to,
      label: listed.label,
      chosen: keyOf(listed.to) === keyOf(to.to),
      ...recipientAgentProfile(run, listed.to),
    }));
    return {
      kind: "writing",
      to: to.to,
      asks: decision ? this.asksOf(decision) : "nothing",
      done: this.done,
      heading: decision
        ? (approval?.starts ?? this.questionOf(decision))
        : stopped
          ? "This run is stopped."
          : null,
      leeway: (approval && desk?.leeway(approval)) ?? null,
      details: [
        ...(approval?.added ? [plain(approval.added)] : []),
        ...(decision ? this.decisionDetails(decision, now) : []),
        ...(stopped ? this.stoppedDetails(run, now) : []),
        ...(this.waitsForModels() ? [plain(READING_OPTIONS)] : []),
      ],
      uncheckedInputs: desk?.view?.operation_inputs ?? {},
      which: decision ? this.whichDecision(decision) : null,
      mayNotFit: this.planFit(decision),
      amount: decision ? this.amountField(decision) : null,
      notes: decision ? this.keptNotes(decision) : [],
      quote: draft?.quote ? placeLabel(draft.quote) : null,
      keepsNote: !!draft?.quote && draft.text.trim() !== "" && !off,
      text: draft?.text ?? "",
      placeholder: to.prompt,
      recipients,
      shownRecipients: recipients.length > 1 || isAnAgent(to.to) ? recipients : [],
      mayAsk: isAnAgent(to.to) && this.may("side_chat.ask"),
      // Of an agent that has not started, it is why nothing can be sent, and the button has it.
      note: to.to.kind === "next_agent" ? null : (to.note ?? null),
      buttons: off
        ? buttons.map((button) => ({ ...button, off: button.off ?? off.text }))
        : buttons,
      off,
      whyOff: off ? [] : whyOff(to.to, buttons, !isEmpty(draft)),
    };
  }

  /** Somebody answered a failure with a retry, and what failed did not start again since. */
  private retryWaits(run: RunView): boolean {
    const failure = run.decisions.findLast(({ open, kind }) => !open && kind === "failure");
    const retried = failure?.resolved_option === RETRY;
    return run.status === "stopped" && retried && !this.startedSince(failure);
  }

  /** What `failure` is about has a row of the thread after its own. */
  private startedSince({ id, node, about_the_checks: checks }: DecisionSummaryView): boolean {
    const { entries } = this;
    const its = entries.findIndex(({ body }) => body.kind === "decision" && body.decision === id);
    const later = its < 0 ? [] : entries.slice(its + 1);
    const rows = later.flatMap((entry) => [...insideOf(entry), entry]);
    return rows.some(({ body }) => {
      if (body.kind !== "step" && body.kind !== "plan") return checks && body.kind === "checks";
      return !checks && (body.node === node || body.node.startsWith(`${node}/`));
    });
  }

  private resumeWord(run: RunView): "Resume" | "Retry" {
    // The box says that a retry waits for the resume, so it must have one.
    return this.retryWaits(run) ? "Resume" : sameModelButton(run);
  }

  /** Why the run stopped, and what the step it stopped at was using. */
  private stoppedDetails(run: RunView, now: number): readonly TonedLine[] {
    const { step, model } = run.stopped_on ?? {};
    return [
      ...stopWords(run, now).map(plain),
      ...(this.retryWaits(run) ? [plain(RETRY_WAITS)] : []),
      ...(model ? [plain(`The ${step} step was using ${model.name}.`)] : []),
    ];
  }

  /** The one the box writes to: the one the person chose while the daemon lists it, else the first. */
  private addressee(): Addressee | null {
    const chosen = this.addressees.find(({ to }) => keyOf(to) === this.chosen);
    return chosen ?? this.addressees[0] ?? null;
  }

  decisionInTheBox(): string | null {
    const to = this.addressee()?.to;
    return to?.kind === "decision" ? to.decision : null;
  }

  /** Who would read a message, by name: `builder`. */
  private agentInTheBox(): string | null {
    const to = this.addressee();
    return to && isAnAgent(to.to) ? nameIn(to.label) : null;
  }

  private writeTo(to: AddresseeKind): Reaction {
    const at = keyOf(to);
    if (!this.addressees.some((listed) => keyOf(listed.to) === at) || !this.backToTheBox()) {
      return NOTHING;
    }
    this.chosen = at;
    if (isAnAgent(to)) {
      const draft = this.draftInTheBox();
      if (draft && isUnused(draft)) draft.audience = "agent";
    }
    return all(focus("text"), this.theBoxShows());
  }

  private whichDecision(at: string): Writing["which"] {
    const open = this.answerable();
    const index = open.indexOf(at);
    const next = open[(index + 1) % open.length];
    if (index < 0 || open.length < 2 || next === undefined) return null;
    return { words: `${index + 1} of ${counted(open.length, "decision", "decisions")}`, next };
  }

  private aDecisionTakesAnEmptyBox(before: RunThread | null) {
    if (!before) return;
    const held = new Set(before.addressees.map(({ to }) => keyOf(to)));
    const opened = this.addressees.some(({ to }) => to.kind === "decision" && !held.has(keyOf(to)));
    const to = this.addressee();
    const unused = !to || isUnused(this.drafts.get(keyOf(to.to)));
    if (opened && this.agentInTheBox() !== null && unused) this.chosen = null;
  }

  /**
   * The draft of the addressee in the box, which writing in it makes the chosen one: the box never
   * turns to somebody else under a person's hands.
   */
  private draftInTheBox(): Draft | null {
    const to = this.addressee();
    if (!to) return null;
    const at = keyOf(to.to);
    const draft = this.drafts.get(at) ?? draftFor(to);
    this.chosen = at;
    this.drafts.set(at, draft);
    return draft;
  }

  /**
   * What the button that takes `place` to the box reads: `Quote in note`, and `Quoted in note` once
   * the box holds it. `null` where nothing can be quoted. A box that confirms takes a quote too, and
   * goes back to its words.
   */
  quoteWords(place: OfAPlan): string | null {
    const to = this.addressee();
    if (!to || to.external) return null;
    const held = this.drafts.get(keyOf(to.to))?.quote;
    const decision = this.decisionInTheBox();
    const isIt = held && placeLabel(held) === placeLabel(place);
    const does = isIt && decision && this.isAbout(decision, place.document) ? "Quoted" : "Quote";
    return `${does} in ${QUOTES_IN[to.to.kind]}`;
  }

  /**
   * Quotes a place. A confirmation that was open goes back to the box, since what it was about to
   * sign changes.
   */
  private quote(place: Quoted): Reaction {
    if (this.addressee()?.external || !this.backToTheBox()) return NOTHING;
    const asNote = this.boxTakesANoteOn(place);
    const draft = this.draftInTheBox();
    if (!draft) return NOTHING;
    if (!asNote) {
      const round = this.roundReplaced(place);
      const name = placeLabel(place);
      draft.text = under(place, draft.text, round === null ? name : `round ${round}, ${name}`);
      return focus("text");
    }
    if (draft.quote && !samePlace(draft.quote, place)) {
      if (draft.text.trim()) draft.aside.push({ place: draft.quote, text: draft.text });
      if (draft.text.trim()) draft.text = "";
    }
    const held = draft.aside.find((note) => samePlace(note.place, place));
    if (held) {
      draft.aside = draft.aside.filter((note) => note !== held);
      append(draft, held.text);
    }
    draft.quote = place;
    return focus("text");
  }

  /**
   * Whether what is in the box is a gate, the one kind of decision whose notes have a place, and
   * `place` is one of what it shows. A line that is no longer in the file has no number there.
   */
  private boxTakesANoteOn({ document, removed }: Quoted): boolean {
    const decision = this.decisionInTheBox();
    if (decision === null || removed) return false;
    return this.kindOf(decision) === "gate" && this.isAbout(decision, document);
  }

  /**
   * Whether a place of the plan `document` is one `decision` shows. A place of no plan, as a changed
   * file or a finding, is of every decision that has its name.
   */
  private isAbout(decision: string, document: string | null): boolean {
    return document === null || this.planOf(decision) === document;
  }

  /**
   * The plan `decision` is about: the one whose gate it is or, for any other decision, the last one
   * the run has.
   */
  planOf(decision: string): string | null {
    const its = this.plans.findLast((plan) => plan.decision === decision) ?? this.plans.at(-1);
    return its?.document ?? null;
  }

  /** The round of the plan `place` is of, when another one replaced it. */
  private roundReplaced({ document }: Quoted): number | null {
    const its = this.plans.findLast((plan) => plan.document === document);
    return its?.card.standing === "replaced" ? its.round : null;
  }

  /**
   * Whether the box holds the note `text` on `place`, for the link of a plan's card that leaves it
   * there. `null` where nobody takes a note on that plan.
   */
  noteOn(place: OfAPlan, text: string): "offered" | "held" | null {
    const decision = this.decisionOn(place.document);
    if (!decision) return null;
    const holds = this.isWrittenOn(decision, place, text) || this.rowWith(decision, place, text);
    return holds ? "held" : "offered";
  }

  private leaveNote(place: Quoted, text: string): Reaction {
    const decision = this.decisionOn(place.document);
    if (!decision || !this.backToTheBox()) return NOTHING;
    this.chosen = keyOf({ kind: "decision", decision });
    const draft = this.draftInTheBox();
    if (!draft) return NOTHING;
    const shows = this.theBoxShows();
    const row = this.rowWith(decision, place, text);
    if (this.isWrittenOn(decision, place, text)) {
      draft.text = draft.text
        .split("\n")
        .filter((line) => line !== text)
        .join("\n");
      if (!draft.text.trim()) draft.quote = null;
      return shows;
    }
    if (row) return all(shows, this.removeNote(row));
    const others = draft.marked.filter((note) => !samePlace(note.place, place));
    draft.marked = [...others, { place, text }];
    return shows;
  }

  /** The decision that takes notes on the plan `document`, while the reader can answer it. */
  private decisionOn(document: string | null): string | null {
    const at = this.plans.findLast((plan) => plan.document === document)?.decision ?? null;
    const to = this.addressees.find(({ to }) => to.kind === "decision" && to.decision === at);
    return at && to && !to.external && this.kindOf(at) === "gate" ? at : null;
  }

  /** The note the person writes in the box is on `place`, and has `text` on a line of its own. */
  private isWrittenOn(decision: string, place: At, text: string): boolean {
    const draft = this.drafts.get(keyOf({ kind: "decision", decision }));
    return !!draft?.quote && samePlace(draft.quote, place) && draft.text.split("\n").includes(text);
  }

  /** The row above the text with the reader's own note `text` on `place`. */
  private rowWith(decision: string, place: At, text: string): KeptNote | undefined {
    return this.keptNotes(decision).find(
      (note) => note.editable && samePlace(note, place) && note.words === text,
    );
  }

  private asksOf(decision: string): Asks {
    const kind = this.decisionEntry(decision)?.decision_kind;
    return kind === "questions" || kind === "failure" ? kind : "decision";
  }

  private kindOf(decision: string): DecisionKind | null {
    return this.held?.decisions.find((held) => held.id === decision)?.kind ?? null;
  }

  /**
   * The words an answer to `decision` takes with it: a text or a note on the quoted place, and what
   * the links of the plan's card left. A note takes the place of the one the daemon has there, so
   * one the person did not write anew carries that one's words too.
   */
  private wordsFor(
    decision: string,
    entry: DecisionMenuEntry,
  ): { text: string | null; notes: PartNote[] } {
    const draft = this.drafts.get(keyOf({ kind: "decision", decision }));
    const text = draft?.text.trim() || null;
    if (!draft) return { text, notes: [] };
    const { quote, marked } = draft;
    const isQuoted = (place: At) => quote !== null && samePlace(quote, place);
    const kept = this.notesOn(decision).filter(({ mine }) => mine);
    const notes = marked.map(({ place, text: left }) => {
      const before = kept.find((note) => samePlace(note, place))?.text;
      return noteOf(place, isQuoted(place) ? [left, text] : [before, left]);
    });
    if (!quote) return { text, notes };
    const words = text ?? (entry.to_node == null ? null : SEE_THE_PLACE);
    const isMarked = marked.some(({ place }) => isQuoted(place));
    if (words && !isMarked) notes.push(noteOf(quote, [words]));
    return { text: null, notes };
  }

  private asksInChat(draft: Draft | undefined): boolean {
    if (!draft) return false;
    if (draft.audience) return draft.audience === "side_chat";
    return isAQuestion(draft.text) && this.may("side_chat.ask") && !this.chat?.unavailable;
  }

  private buttons(run: RunView, { to, note }: Addressee): Button[] {
    const draft = this.drafts.get(keyOf(to));
    const text = draft?.text.trim() ?? "";
    const written = !isEmpty(draft);
    const mayAsk = this.may("side_chat.ask");
    const asks = this.asksInChat(draft);
    const offWithoutWords = (why: string) => ({ off: written ? null : why });
    const buttons: Button[] = [];
    if (asks || (text !== "" && !this.chatOpen && mayAsk)) {
      buttons.push(
        buttonOf({ kind: "ask_in_side_chat" }, "Ask in side chat", {
          main: asks,
          off: !mayAsk ? this.chatOff() : text ? null : "Write a question first.",
        }),
      );
    }
    if ((asks && isAnAgent(to)) || this.waitsForModels()) return buttons;
    switch (to.kind) {
      case "session":
        if (this.allows({ kind: "interrupt", session: to.session })) {
          buttons.push(buttonOf({ kind: "interrupt" }, "Interrupt turn…"));
        }
        buttons.push(
          buttonOf({ kind: "send" }, "Send", {
            main: true,
            ...offWithoutWords("Write a message first."),
          }),
        );
        break;
      case "next_agent":
        buttons.push(
          buttonOf({ kind: "send" }, "Send", {
            main: true,
            off: note ?? "It has not started yet",
          }),
        );
        break;
      case "decision":
        buttons.push(...this.optionButtons(to.decision, written, asks));
        break;
      case "next_run": {
        if (this.followUpRefused) {
          buttons.push(buttonOf({ kind: "set_up_follow_up" }, "Set it up in New run"));
        }
        if (run.status !== "stopped") {
          buttons.push(
            buttonOf({ kind: "start_follow_up" }, "Start follow-up", {
              main: !asks,
              ...(this.startsAFollowUp
                ? { off: "Starting…" }
                : offWithoutWords("Say what should change next first.")),
            }),
          );
          break;
        }
        buttons.push(
          buttonOf({ kind: "start_over" }, "Start over", {
            main: written && !asks,
            ...offWithoutWords("Say what should change first."),
          }),
        );
        if (this.allows({ kind: "resume" })) {
          const same = buttonOf({ kind: "resume" }, this.resumeWord(run), { main: !written });
          buttons.push(...this.waysOn(same));
        }
      }
    }
    return buttons;
  }

  private press(press: Press, now: number): Reaction {
    this.closeThePicker();
    const writing = this.writingBox(now);
    if (writing.kind !== "writing" || writing.off) return NOTHING;
    const same = (button: Button) => JSON.stringify(button.press) === JSON.stringify(press);
    const button = writing.buttons.find(same);
    if (!button) return NOTHING;
    if (press.kind === "option") return this.pressOption(press.option, now);
    if (button.off !== null) return NOTHING;
    switch (press.kind) {
      case "send":
        return this.sendMessage();
      case "interrupt":
        return writing.to.kind === "session"
          ? this.askTo({ kind: "interrupt", session: writing.to.session }, now)
          : NOTHING;
      case "ask_in_side_chat":
        return this.askAside();
      case "start_over":
        return this.askTo({ kind: "start_over" }, now);
      case "resume":
        return this.askTo({ kind: "resume" }, now);
      case "continue":
        return this.askToContinue(now);
      case "start_follow_up": {
        const params = this.nextRun();
        if (!params) return NOTHING;
        this.startsAFollowUp = true;
        this.followUpRefused = false;
        this.done = [];
        return send({ kind: "start", params });
      }
      case "set_up_follow_up": {
        const request = writing.text.trim();
        return { ...NOTHING, open: { kind: "new_run", follows: this.id, request } };
      }
    }
  }

  // Messages.

  private sendMessage(): Reaction {
    const to = this.addressee()?.to;
    const message = to?.kind === "session" ? this.messageTo(to.session) : null;
    const draft = this.draftInTheBox();
    if (!message || !draft) return NOTHING;
    draft.text = "";
    delete draft.audience;
    this.done = [];
    this.outgoing_.push(message);
    return all(this.steer(message), focus("text"));
  }

  /** What is written to `session`, as the message that goes to it. `null` while nothing is. */
  private messageTo(session: string): Outgoing | null {
    const to = keyOf({ kind: "session", session });
    const draft = this.drafts.get(to);
    const text = draft?.text.trim();
    if (!draft || !text) return null;
    const ticket = this.ticket();
    const sent = { session, key: this.keyFor(ticket) };
    return { ticket, to, sent, addressed: draft.addressed, text, state: { kind: "sending" } };
  }

  /** What sends `message`. `null` for words nobody sent. */
  private sends({ sent, text }: Outgoing): SessionMessageParams | null {
    if (!sent) return null;
    const { session, key } = sent;
    return { run_id: this.id, session_id: session, message: text, idempotency_key: key };
  }

  private steer(message: Outgoing): Reaction {
    const params = this.sends(message);
    return params ? send({ kind: "steer", ticket: message.ticket, params }) : NOTHING;
  }

  messageAccepted(ticket: Ticket): Reaction {
    this.messageIs(ticket, { kind: "accepted" });
    this.messagesArrive();
    return this.readThread();
  }

  /** The daemon did not take it. Its words stay, with why. */
  messageRefused(ticket: Ticket, error: ProtocolError): Reaction {
    this.messageIs(ticket, { kind: "not_sent", reason: presentInline(error) });
    return NOTHING;
  }

  private messageIs(ticket: Ticket, state: MessageState) {
    const message = this.outgoing_.find((held) => held.ticket === ticket);
    if (message) message.state = state;
  }

  /** The words that went with an interrupt leave the box when nobody knows if they arrived. */
  private leavesTheBoxUnsent(message: Outgoing, reason: string) {
    this.drafts.delete(message.to);
    this.outgoing_.push({ ...message, state: { kind: "not_sent", reason } });
  }

  /**
   * Lets go of every message whose key the thread has. The daemon may word it otherwise than it was
   * sent, and it may have refused a message it recorded.
   */
  private messagesArrive() {
    const keys = this.entries.map(({ body }) => body.kind === "message" && body.idempotency_key);
    const arrived = new Set(keys);
    this.outgoing_ = this.outgoing_.filter(({ sent }) => !sent || !arrived.has(sent.key));
  }

  private sendAgain(ticket: Ticket): Reaction {
    const offered = this.outgoing().some((held) => held.ticket === ticket && held.sendsAgain);
    const message = this.outgoing_.find((held) => held.ticket === ticket);
    if (this.link.kind !== "online" || !offered || !message) return NOTHING;
    message.state = { kind: "sending" };
    return this.steer(message);
  }

  private takeBack(ticket: Ticket): Reaction {
    const message = this.outgoing_.find((held) => held.ticket === ticket);
    if (message?.state.kind !== "not_sent" || this.confirming) return NOTHING;
    const draft = this.draftInTheBox();
    if (!draft) return NOTHING;
    this.outgoing_ = this.outgoing_.filter((held) => held !== message);
    append(draft, message.text);
    return focus("text");
  }

  /**
   * The messages the thread does not have: on their way, or not sent. They go after its last entry,
   * oldest first.
   */
  outgoing(): readonly OutgoingMessage[] {
    const listed = new Set(this.addressees.map(({ to }) => keyOf(to)));
    const cameOfIt = (state: MessageState) => {
      const word = capital(wordOf("MessageState", state));
      return state.kind === "not_sent" ? `${word}. ${state.reason}` : word;
    };
    return this.outgoing_.map(({ ticket, text, state, addressed, sent, to }) => ({
      ticket,
      text,
      state,
      says: `${addressed} · ${cameOfIt(state)}`,
      sendsAgain: state.kind === "not_sent" && sent !== null && listed.has(to),
    }));
  }

  /**
   * What is written to somebody the daemon no longer lists goes to the agent that goes on with their
   * step, and becomes a message that did not arrive when there is none. The words of an answer nobody
   * knows the end of wait for what the daemon says of it.
   */
  private draftsFollowTheirAddressee() {
    const listed = new Set(this.addressees.map(({ to }) => keyOf(to)));
    const stays = (at: string, { to }: Draft) =>
      listed.has(at) || (to.kind === "decision" && this.waitsForItsEnd(to.decision));
    const gone = [...this.drafts].filter(([at, draft]) => !stays(at, draft));
    // By whom they were for, as the twin keeps them, whichever was written first.
    gone.sort(([a], [b]) => (a < b ? -1 : 1));
    for (const [at, draft] of gone) {
      this.drafts.delete(at);
      const agent = this.whoGoesOnFor(draft);
      if (!agent) {
        this.staysUnsent(at, draft, this.whyNobodyGotIt(draft.to));
        continue;
      }
      const key = keyOf(agent.to);
      if (this.chosen === at) this.chosen = key;
      const goesOn = this.drafts.get(key) ?? draftFor(agent);
      if (draft.audience && (isUnused(goesOn) || draft.audience === "side_chat")) {
        goesOn.audience = draft.audience;
      }
      if (!isEmpty(draft)) append(goesOn, draft.text);
      this.drafts.set(key, goesOn);
    }
  }

  /** Why words to somebody the daemon no longer lists were not sent. */
  private whyNobodyGotIt(to: AddresseeKind): string {
    switch (to.kind) {
      case "decision":
        return this.closedWithItsRun(to.decision)
          ? "The run ended before you sent this."
          : ANSWERED_BEFORE;
      case "next_run":
        return this.held?.status === "closed"
          ? "The run was closed before you sent this."
          : "The run went on before you sent this.";
      case "session":
        return "Its turn ended before you sent this.";
      case "next_agent":
        return "It had not started when you wrote this.";
    }
  }

  /** Everything `draft` holds, as a message that did not arrive. */
  private staysUnsent(to: string, draft: Draft, reason: string) {
    const text = allOf(draft);
    if (text) this.didNotGo(to, { addressed: draft.addressed, text }, reason);
  }

  private didNotGo(to: string, { addressed, text }: Unsent, reason: string) {
    const ticket = this.ticket();
    const state = { kind: "not_sent" as const, reason };
    this.outgoing_.push({ ticket, to, sent: null, addressed, text, state });
  }

  /**
   * The notes of a decision that closed before the daemon answered for them, or after it refused
   * them. They are messages from here on, and the answer to each still settles it.
   */
  private notesOutlive(decision: string, notes: readonly Keeping[]) {
    for (const { ticket, addressed, place, text, refused } of notes) {
      this.outgoing_.push({
        ticket,
        to: keyOf({ kind: "decision", decision }),
        sent: null,
        addressed,
        text: under(place, text),
        state: refused === null ? { kind: "sending" } : { kind: "not_sent", reason: refused },
      });
    }
  }

  /**
   * The agent that goes on with the step a draft was for: the one that started there, or the one that
   * has the step now.
   */
  private whoGoesOnFor({ to, label }: Draft): Addressee | null {
    if (!isAnAgent(to)) return null;
    const step = to.kind === "next_agent" ? to.node : null;
    const started = this.held?.sessions.filter(({ node }) => node === step).map(({ id }) => id);
    const goesOn = this.addressees.find((one) => {
      const starts = one.to.kind === "session" && started?.includes(one.to.session);
      return starts || (isAnAgent(one.to) && one.label === label);
    });
    return goesOn ?? null;
  }

  // The next run.

  /**
   * The start of a run that follows this one with what the box says. It names no base: the daemon
   * knows whether the project has this run's change already.
   */
  private nextRun(): RunStartParams | null {
    const run = this.held;
    const request = this.drafts.get(NEXT)?.text.trim();
    if (!run || request === undefined) return null;
    const workspace = run.target?.workspace;
    return {
      follows: this.id,
      ...(workspace ? { workspace } : {}),
      ...(run.project ? { project: run.project } : {}),
      workflow: run.workflow,
      request,
      idempotency_key: this.nameOfTheStart(request),
      return_after_commit: true,
    };
  }

  /**
   * The daemon answers a key it knows with the run it has, whatever the request says now, so each
   * request has its own.
   */
  private nameOfTheStart(request: string): string {
    if (this.unansweredStart?.request !== request) {
      this.unansweredStart = { request, key: this.keyFor(this.ticket()) };
    }
    return this.unansweredStart.key;
  }

  /** The run that follows this one exists: the screen goes there. */
  started({ id: run, warnings = [] }: RunStartResult): Reaction {
    this.startsAFollowUp = false;
    this.followUpRefused = false;
    this.unansweredStart = null;
    this.confirming = null;
    this.done = [];
    this.drafts.delete(NEXT);
    return { ...NOTHING, open: { kind: "run", run, warnings } };
  }

  /** This run is one that a person started just now, with these warnings of what they gave it. */
  beganWith(warnings: readonly string[]) {
    this.done = warnings.map(caution);
  }

  // Reading decisions.

  /**
   * Reads every open decision the reader can answer, those whose last read is still on its way once
   * more after it.
   */
  private readDecisions(): Reaction {
    // What a page kept over a reload is here before the run, which alone says what is still open.
    if (!this.held) return NOTHING;
    const open = this.openDecisions();
    for (const decision of [...this.desks.keys()]) {
      if (open.includes(decision) || this.waitsForItsEnd(decision)) continue;
      this.theDeskCloses(decision, null, this.whyNobodyGotIt({ kind: "decision", decision }));
    }
    if (!this.open) return NOTHING;
    const mine = open.filter((decision) => this.mayAnswer(decision));
    return all(...mine.map((decision) => this.readDecision(decision)));
  }

  /**
   * The decision is over for this window. Its answers and its notes that did not go with `answer`
   * become messages that did not arrive.
   */
  private theDeskCloses(decision: string, answer: DecisionResolveParams | null, reason: string) {
    const desk = this.desks.get(decision);
    if (!desk) return;
    this.desks.delete(decision);
    this.notesOutlive(decision, desk.keeping);
    if (desk.unsent && !(answer && desk.answersWentWith(answer))) {
      this.didNotGo(keyOf({ kind: "decision", decision }), desk.unsent, reason);
    }
  }

  /** The same, with what the box holds for it. */
  private theDecisionIsOver(
    decision: string,
    answer: DecisionResolveParams | null,
    reason: string,
  ) {
    const at = keyOf({ kind: "decision", decision });
    if (this.chosen === at) this.chosen = null;
    const draft = this.drafts.get(at);
    this.drafts.delete(at);
    if (draft) {
      this.staysUnsent(at, answer ? whatStays(draft, answer) : draft, reason);
    }
    this.theDeskCloses(decision, answer, reason);
  }

  /** Reads the decisions the reader turns out to be able to answer and nobody read. */
  private readUnreadDecisions(): Reaction {
    if (!this.open) return NOTHING;
    const unread = this.openDecisions().filter((decision) => {
      const desk = this.desks.get(decision);
      return (
        this.mayAnswer(decision) &&
        (!desk || (desk.view === null && desk.reading.idle && desk.unread === null))
      );
    });
    return all(...unread.map((decision) => this.readDecision(decision)));
  }

  private openDecisions(): readonly string[] {
    return (this.held?.decisions ?? []).flatMap(({ open, id }) => (open ? [id] : []));
  }

  private readDecision(decision: string): Reaction {
    const desk = this.desk(decision);
    if (!desk.reading.ask()) return NOTHING;
    desk.asked = this.ticket();
    return this.askForDecision(desk.asked, decision);
  }

  private askForDecision(ticket: Ticket, decision: string): Reaction {
    const params = { run_id: this.id, decision_id: decision };
    return send({ kind: "read_decision", ticket, params });
  }

  /** A decision as it is. An answer to a read nobody waits for changes nothing. */
  decisionRead(ticket: Ticket, view: DecisionView, now: number): Reaction {
    const again = this.askedAgain;
    if (again?.ticket === ticket) {
      this.askedAgain = null;
      this.desk(view.id).shows(view);
      return this.withheldRead(again.option, now);
    }
    if (this.confirming?.waitsFor === ticket) {
      this.desk(view.id).shows(view);
      const reads = this.confirmationRead(this.confirming, view, now);
      return all(reads, this.theBoxShows());
    }
    const desk = this.desk(view.id);
    if (desk.asked !== ticket) return NOTHING;
    const next = desk.reading.done();
    desk.asked = null;
    desk.unread = null;
    desk.shows(view);
    this.theOfferMayHaveChanged(view.id);
    return all(this.theBoxShows(), next ? this.readDecision(view.id) : NOTHING);
  }

  decisionUnread(ticket: Ticket, error: ProtocolError): Reaction {
    if (this.askedAgain?.ticket === ticket) {
      this.askedAgain = null;
      this.done = [bad(presentInline(error))];
      return NOTHING;
    }
    if (this.confirming?.waitsFor === ticket) {
      this.confirming.waitsFor = null;
      this.confirming.outdated = unreadSays("the decision", error);
      return NOTHING;
    }
    for (const [decision, desk] of this.desks) {
      if (desk.asked === ticket) {
        const next = desk.reading.done();
        desk.asked = null;
        desk.unread = error;
        return next ? this.readDecision(decision) : NOTHING;
      }
    }
    return NOTHING;
  }

  private desk(decision: string): Desk {
    const desk = this.desks.get(decision) ?? new Desk();
    this.desks.set(decision, desk);
    return desk;
  }

  /**
   * The lines between the question and the options: the daemon's, which every client reads in the
   * thread, then what only somebody about to answer needs.
   */
  private decisionDetails(decision: string, now: number): TonedLine[] {
    const entry = this.decisionEntry(decision);
    const lines = [
      ...(entry?.detail ? [plain(entry.detail)] : []),
      ...(entry?.caution ? [caution(entry.caution)] : []),
      ...(entry?.not_in_the_plan ? [beside(entry.not_in_the_plan)] : []),
    ];
    const desk = this.desks.get(decision);
    if (!desk) return lines;
    const { view } = desk;
    if (view) {
      lines.push(...desk.answeredLines());
      if (view.kind === "failure") lines.push(...driftLines(view.config_drift));
    } else if (desk.unread) {
      lines.push(bad(unreadSays("what it offers", desk.unread)));
    } else {
      lines.push(plain(READING_OPTIONS));
    }
    if (entry?.state.kind === "open" && entry.state.deadline) {
      lines.push(deadlineSays(entry.state.deadline, now));
    }
    return lines;
  }

  /** The options of `decision`. The menu names first what goes forward, and it stands last. */
  private optionButtons(decision: string, written: boolean, asks: boolean): Button[] {
    const view = this.desks.get(decision)?.view;
    if (!view) return [];
    const main = asks ? null : mainOption(view.menu, written);
    const withNote = returnWithNote(view);
    return view.menu.toReversed().flatMap((entry) => {
      let label = this.nameOf(decision, entry);
      if (written && entry.to_node != null) {
        label = withNote ?? `${label} with this note`;
      }
      const option = buttonOf({ kind: "option", option: entry.option }, label, {
        to: leadsTo(view, entry),
        main: main === entry.option,
        recommended: entry.recommended,
        off: entry.offered ? null : (entry.not_offered_reason ?? "It is not available."),
      });
      return entry.option === RETRY ? this.waysOn(option) : [option];
    });
  }

  /**
   * What `entry` is called. The daemon names a grant of each amount to tap, so one of another amount
   * has no name until it is read.
   */
  private nameOf(decision: string, entry: DecisionMenuEntry): string {
    const { grant } = entry;
    const field = grant && this.amountField(decision);
    if (!grant || !field) return entry.label;
    const sent = amountSent(field.text, field.proposed);
    if (sent === grant.amount) return entry.label;
    const tapped = grant.choices?.find(({ amount }) => amount === sent);
    return tapped?.label ?? GRANT_AS_WRITTEN;
  }

  private amountField(decision: string): AmountField | null {
    const desk = this.desks.get(decision);
    const grant = desk?.view?.menu.find((entry) => entry.grant)?.grant;
    return desk && grant ? amountFieldOf(grant, desk.amount) : null;
  }

  private planFit(decision: string | null): PlanFit | null {
    const fit = decision === null ? null : this.desks.get(decision)?.view?.may_not_fit;
    return fit ? planFitOf(fit) : null;
  }

  // Questions.

  questions(decision: string): QuestionsCard | null {
    const desk = this.desks.get(decision);
    if (!desk || desk.questions.length === 0) return null;
    const controls = {
      text: () => ({ kind: "text" as const }),
      choice: (values: readonly string[]) => ({ kind: "choice" as const, values }),
      bool: () => ({ kind: "yes_or_no" as const }),
    };
    return {
      decision,
      answered: desk.answered(),
      rows: desk.questions.map((asked) => {
        const answer = desk.answer(asked);
        const missing = !answer && asked.required !== false;
        return {
          id: asked.id,
          text: asked.text,
          control: controls[asked.type](asked.values ?? []),
          answer: answer ? shownAnswer(asked, answer.words) : "",
          says: answer?.assumed ? "Assumed" : missing ? "Required" : "",
        };
      }),
    };
  }

  private answerQuestion(decision: string, question: string, answer: string | null): Reaction {
    // What they were about to sign changed by their own hand.
    const { asks } = this.confirming ?? {};
    if (asks?.kind === "answer" && asks.decision === decision) this.backToTheBox();
    const desk = this.desks.get(decision);
    if (!desk) return NOTHING;
    if (answer?.trim()) desk.answers.set(question, answer);
    else desk.answers.delete(question);
    const at = keyOf({ kind: "decision", decision });
    const to = this.addressees.find((one) => keyOf(one.to) === at);
    const text = desk.answersOfThePerson();
    desk.unsent = to && text ? { addressed: addressed(to), text } : null;
    return NOTHING;
  }

  // Places.

  places(decision: string): readonly Place[] {
    return this.desks.get(decision)?.places() ?? [];
  }

  /** The places the reader opened before, on this screen or on another. */
  openedPlaces(decision: string, places: readonly string[]) {
    const desk = this.desk(decision);
    for (const place of places) desk.opened.add(place);
  }

  /**
   * What the thread shows of the decision in the box counts as opened: the whole of it, and its
   * questions.
   */
  private markWhatTheBoxShows(): Reaction {
    const decision = this.open ? this.decisionInTheBox() : null;
    if (!decision) return NOTHING;
    return all(this.markOpened(decision, "overview"), this.markOpened(decision, "questions"));
  }

  private markOpened(decision: string, place: string): Reaction {
    const desk = this.desk(decision);
    if (!desk.unopened().some((held) => held.id === place)) return NOTHING;
    desk.opened.add(place);
    const params = { run_id: this.id, decision_id: decision, place };
    return send({ kind: "mark_opened", params });
  }

  // Notes.

  /**
   * The notes on what the decision in the box shows, for the evidence to put each on its place.
   * Evidence of a plan that decision is not about has none.
   */
  notes(document: string | null): readonly KeptNote[] {
    const decision = this.decisionInTheBox();
    return decision && this.isAbout(decision, document) ? this.keptNotes(decision) : [];
  }

  /**
   * The notes above the text: the kept ones, then those on their way or refused, then what the links
   * of the plan's card left, then the private ones.
   */
  private keptNotes(decision: string): KeptNote[] {
    const desk = this.desks.get(decision);
    if (!desk) return [];
    return [
      ...this.notesOn(decision).map((note) => {
        const by = note.mine ? null : note.author;
        return noteRow(note, note.text, { kind: "kept", by });
      }),
      ...desk.keeping.map(({ place, text, refused }) =>
        noteRow(
          place,
          text,
          refused === null ? { kind: "keeping" } : { kind: "not_kept", reason: refused },
        ),
      ),
      ...this.marked(decision).map(({ place, text }) => noteRow(place, text, { kind: "marked" })),
      ...this.aside(decision).map(({ place, text }) => noteRow(place, text, { kind: "private" })),
    ];
  }

  /** The notes the daemon keeps for the next answer to `decision`. */
  private notesOn(decision: string): readonly NoteView[] {
    return (this.desks.get(decision)?.view?.notes ?? []).filter(
      ({ state }) => state === "pending" || state === "waiting_for_task",
    );
  }

  /** What the links of the plan's card left for the answer to `decision`. */
  private marked(decision: string): Draft["marked"] {
    return this.drafts.get(keyOf({ kind: "decision", decision }))?.marked ?? [];
  }

  /** The notes of `decision` only this window has. */
  private aside(decision: string): Draft["aside"] {
    return this.drafts.get(keyOf({ kind: "decision", decision }))?.aside ?? [];
  }

  private keepNote(): Reaction {
    const decision = this.decisionInTheBox();
    if (this.confirming || this.link.kind !== "online" || !decision) return NOTHING;
    const draft = this.draftInTheBox();
    const place = draft?.quote;
    const text = draft?.text.trim();
    if (!draft || !place || !text) return NOTHING;
    draft.quote = null;
    draft.text = "";
    const ticket = this.ticket();
    const { addressed } = draft;
    this.desk(decision).keeping.push({ ticket, addressed, place, text, refused: null });
    return all(this.sendNote(ticket, decision, place, text), focus("text"));
  }

  private sendNote(ticket: Ticket, decision: string, place: At, text: string): Reaction {
    this.desk(decision).notesSent.add(ticket);
    const params = {
      run_id: this.id,
      decision_id: decision,
      part: place.part,
      ...(place.passage ? { passage: place.passage } : {}),
      text,
    };
    return send({ kind: "keep_note", ticket, params });
  }

  /** The daemon has the note, or let go of it. */
  noteKept(ticket: Ticket, view: DecisionView): Reaction {
    this.outgoing_ = this.outgoing_.filter((message) => message.ticket !== ticket);
    const desk = this.desks.get(view.id);
    if (desk) {
      desk.keeping = desk.keeping.filter((note) => note.ticket !== ticket);
      desk.shows(view);
    }
    return this.noteAnswered(ticket);
  }

  /** An answer that waited for this note alone is read with it. */
  private noteAnswered(ticket: Ticket): Reaction {
    for (const desk of this.desks.values()) desk.notesSent.delete(ticket);
    return this.readOnceTheNotesArrive();
  }

  /** The daemon did not keep it. Its words stay, with why. */
  noteRefused(ticket: Ticket, error: ProtocolError): Reaction {
    const notes = [...this.desks.values()].flatMap((desk) => desk.keeping);
    const note = notes.find((held) => held.ticket === ticket);
    const inline = presentInline(error);
    if (note) note.refused = inline;
    else if (this.outgoing_.some((message) => message.ticket === ticket)) {
      return this.messageRefused(ticket, error);
    } else this.done = [bad(`The note is still there. ${inline}`)];
    return this.noteAnswered(ticket);
  }

  /**
   * The decision in the box, while `note` is one of its rows. Several can stand on one place, each
   * somebody else's or in another state, so a row acts for itself alone.
   */
  private decisionOf(note: KeptNote): string | null {
    const decision = this.decisionInTheBox();
    const row = JSON.stringify(note);
    const stands =
      decision && this.keptNotes(decision).some((held) => JSON.stringify(held) === row);
    return stands ? decision : null;
  }

  /**
   * Puts a note back in the box to be written on. A kept one stays kept until its new words take its
   * place.
   */
  private openNote(note: KeptNote): Reaction {
    const decision = note.editable ? this.decisionOf(note) : null;
    if (!decision) return NOTHING;
    const desk = this.desk(decision);
    switch (note.standing.kind) {
      case "keeping":
        return NOTHING;
      case "private": {
        const held = this.aside(decision).find(({ place }) => samePlace(place, note));
        // Quoting its place brings its words back.
        return held ? this.quote(held.place) : NOTHING;
      }
      case "marked": {
        const held = this.marked(decision).find(({ place }) => samePlace(place, note));
        if (!held) return NOTHING;
        this.unmark(decision, held.place);
        return this.writeOn(held.place, held.text);
      }
      case "not_kept": {
        const refused = desk.keeping.find((held) => isRowOf(note, held));
        if (!refused) return NOTHING;
        desk.keeping = desk.keeping.filter((held) => held !== refused);
        return this.writeOn(refused.place, refused.text);
      }
      case "kept": {
        const isIt = (held: NoteView) =>
          held.mine && samePlace(held, note) && held.text === note.words;
        const kept = desk.view?.notes?.find(isIt);
        if (!kept) return NOTHING;
        const { part, passage, quoted_lines: lines } = kept;
        const words = lines?.[0]?.[1] ?? "";
        return this.writeOn(
          { part, passage: passage ?? null, document: null, removed: false, words },
          kept.text,
        );
      }
    }
  }

  private writeOn(place: Quoted, words: string): Reaction {
    const reaction = this.quote(place);
    const draft = this.draftInTheBox();
    if (draft) append(draft, words);
    return reaction;
  }

  private removeNote(note: KeptNote): Reaction {
    const decision = note.editable ? this.decisionOf(note) : null;
    if (!decision) return NOTHING;
    switch (note.standing.kind) {
      case "kept":
        return this.link.kind === "online"
          ? this.sendNote(this.ticket(), decision, note, "")
          : NOTHING;
      case "not_kept": {
        const desk = this.desk(decision);
        desk.keeping = desk.keeping.filter((held) => !isRowOf(note, held));
        return NOTHING;
      }
      case "marked":
        this.unmark(decision, note);
        return NOTHING;
      case "private": {
        const draft = this.drafts.get(keyOf({ kind: "decision", decision }));
        if (draft) draft.aside = draft.aside.filter((held) => !samePlace(held.place, note));
        return NOTHING;
      }
      default:
        return NOTHING;
    }
  }

  private unmark(decision: string, place: At) {
    const draft = this.drafts.get(keyOf({ kind: "decision", decision }));
    if (draft) draft.marked = draft.marked.filter((note) => !samePlace(note.place, place));
  }

  // A person goes on from a stopped run, or from the question about a step that failed. Both have
  // two ways: `Resume` or `Retry` keeps the model the session had, and `Continue` takes another
  // one. The pill beside them says which one and opens the picker. `Continue` is there only while
  // the pill says another model, so no two buttons do the same.

  /** The sessions a person has yet to go on from. */
  private stoppedSessions(): readonly StoppedSessionView[] {
    const views = [this.held, ...[...this.desks.values()].map(({ view }) => view)];
    return views.flatMap((view) => (view?.stopped_on ? [view.stopped_on] : []));
  }

  /** Whether what `pick` is for still waits. */
  private waitsFor({ stoppedOn }: NextPick): boolean {
    return this.stoppedSessions().some((session) => sameSession(session, stoppedOn));
  }

  /** The session the box is about and its stop, while the reader can go on from it. */
  private stoppedInTheBox(): { stop: string; session: StoppedSessionView } | null {
    const to = this.addressee()?.to;
    if (to?.kind === "decision") {
      const session = this.offersRetry() ? this.desks.get(to.decision)?.view?.stopped_on : null;
      return session ? { stop: stopOf(to.decision, null), session } : null;
    }
    const session =
      to?.kind === "next_run" && this.allows({ kind: "resume" }) ? this.held?.stopped_on : null;
    return session ? { stop: stopOf(null, this.held?.stop_reason), session } : null;
  }

  /** Whether the decision in the box offers to run the failed step again. */
  private offersRetry(): boolean {
    const decision = this.decisionInTheBox();
    const menu = decision ? (this.desks.get(decision)?.view?.menu ?? []) : [];
    return menu.some(({ option, offered }) => option === RETRY && offered);
  }

  private nextModel(): NextModel | null {
    const stopped = this.stoppedInTheBox();
    if (!stopped) return null;
    const known = this.nextModels.find(({ next }) => sameSession(next.stoppedOn, stopped.session));
    return known?.next ?? null;
  }

  /**
   * Once the box is about a session that stopped, asks what it can go on with, and again each time it
   * stops. A pick goes away with the session it was for.
   */
  private followTheStops(): Reaction {
    const waits = this.stoppedSessions();
    this.nextModels = this.nextModels.filter(({ next }) =>
      waits.some((session) => sameSession(session, next.stoppedOn)),
    );
    const stopped = this.open ? this.stoppedInTheBox() : null;
    if (!stopped) return NOTHING;
    const { stop, session } = stopped;
    const known = this.nextModels.find(({ next }) => sameSession(next.stoppedOn, session));
    if (known?.askedAt === stop) return NOTHING;
    if (known) {
      known.askedAt = stop;
      return askForModels(known.next);
    }
    const next = new NextModel(session);
    this.nextModels = [...this.nextModels, { askedAt: stop, next }];
    return askForModels(next);
  }

  /** The window shows again: a list can be old, and an account out of quota can have some again. */
  private askForModelsAgain(): Reaction {
    const next = this.nextModel();
    return next ? askForModels(next) : NOTHING;
  }

  /**
   * Whether the first answer about the models is on its way. It says which button goes on with what,
   * so until it lands the box has none that a person could miss.
   */
  private waitsForModels(): boolean {
    return this.nextModel()?.waitsForItsLists() ?? false;
  }

  private modelAct(act: ModelAct): Reaction {
    const next = this.nextModel();
    if (!next || this.link.kind !== "online" || this.confirming) return NOTHING;
    switch (act.kind) {
      case "open":
        return readModels(next.open());
      case "step":
        return readModels(next.act(act.step));
      case "close":
        next.close();
        return NOTHING;
    }
  }

  /** Something else than the picker has the person: it closes on the model it shows. */
  private closeThePicker() {
    for (const { next } of this.nextModels) next.close();
  }

  /** The picker of models, or `null` while it is closed. */
  models(now: number): ModelsView | null {
    return this.nextModel()?.view(now) ?? null;
  }

  /**
   * The buttons that go on from what the box is about: `same`, which keeps the model the session had,
   * and `Continue` while the pill says another one. The pill goes with the one that takes what it says.
   */
  private waysOn(same: Button): readonly Button[] {
    const next = this.nextModel();
    if (!next) return [same];
    const model = next.pill(this.held);
    if (next.keepsItsModel()) return [{ ...same, model }];
    // Another one leads when a person picked it, or when the one it had cannot run. Nobody knows that
    // of a session whose model nobody knows.
    const leads = next.isSettled() || next.stoppedOn.model != null;
    return [
      { ...same, main: same.main && !leads },
      buttonOf({ kind: "continue" }, "Continue", { main: same.main && leads, model }),
    ];
  }

  private askToContinue(now: number): Reaction {
    const next = this.nextModel();
    const pick = next?.pick();
    const choice = next?.goesOnWith();
    if (!next || !pick || !choice) return NOTHING;
    const goesOnWith = { stoppedOn: next.stoppedOn, pick, name: modelWords(choice) };
    return this.decisionInTheBox() === null
      ? this.askTo({ kind: "resume" }, now, goesOnWith)
      : this.pressOption(RETRY, now, goesOnWith);
  }

  modelsRead(refresh: Refresh, lists: readonly ProviderModelsView[]): Reaction {
    return all(...this.nextModels.map(({ next }) => readModels(next.modelsListed(refresh, lists))));
  }

  /** `provider.models` could not say. The person goes on with what is known. */
  modelsUnread(refresh: Refresh): Reaction {
    for (const { next } of this.nextModels) next.modelsUnlisted(refresh);
    return NOTHING;
  }

  providersRead(providers: readonly ProviderStatusView[]): Reaction {
    for (const { next } of this.nextModels) next.providersRead(providers);
    return NOTHING;
  }

  // Confirming.

  private allows(act: RunAct): boolean {
    const run = this.held;
    if (!run) return false;
    const ended = isFinal(run);
    const stopped = run.status === "stopped";
    switch (act.kind) {
      case "interrupt": {
        const listed = this.addressees.some(
          ({ to }) => to.kind === "session" && to.session === act.session,
        );
        return listed && run.sessions.some(({ id, active }) => id === act.session && active);
      }
      case "stop":
        return !ended && !stopped && this.may("run.stop");
      case "resume":
        return stopped && this.may("run.resume");
      case "resume_from_checkpoint":
        return waitsForAWorker(run) && this.may("run.resume");
      case "close":
        return !ended && this.may("run.close");
      case "delete":
        return (ended || stopped) && this.may("run.delete");
      case "raise_limit":
        return !ended && this.may("run.grant");
      case "start_over":
        return stopped && this.addressees.some(({ to }) => to.kind === "next_run");
    }
  }

  private askTo(act: RunAct, now: number, goesOnWith: NextPick | null = null): Reaction {
    const { held: run } = this;
    if (!run || !this.allows(act) || this.link.kind !== "online" || this.isSigning()) {
      return NOTHING;
    }
    this.done = [];
    const open = confirmingOf({ kind: "act", act }, run.revision, now, goesOnWith);
    const limit = limitToRaise(run);
    this.confirming = {
      ...open,
      limit: limit ? limitOf(limit.cap, limit.node || null) : open.limit,
    };
    return all(this.previewTheGrant(), focus("confirmation"));
  }

  /** Opens the form of a limit on what the whole run may use, whatever limit was reached. */
  private raiseTheLimitOfTheRun(now: number): Reaction {
    const closest = this.held && closestLimit(this.held);
    if (!closest || !this.backToTheBox()) return NOTHING;
    this.usageOpen = false;
    this.done = [];
    const act = { kind: "raise_limit" } as const;
    const open = confirmingOf({ kind: "act", act }, null, now);
    this.confirming = { ...open, limit: limitOf(closest) };
    return all(this.previewTheGrant(), focus("confirmation"));
  }

  /** Asks what a grant of the limit in the form would do, unless it is known. */
  private previewTheGrant(): Reaction {
    const open = this.confirming;
    if (!open || !raisesALimit(open)) return NOTHING;
    // What was asked about another limit says nothing of this one.
    open.waitsFor = null;
    open.limit = { ...open.limit, unread: null };
    const { cap, node, amount } = open.limit;
    if (LIMITS[cap].measure === null || isWorded(open.limit)) return NOTHING;
    const text = amount?.trim();
    const params = {
      run_id: this.id,
      cap,
      ...(node === null ? {} : { node }),
      ...(text ? { text } : {}),
    };
    const ticket = this.ticket();
    open.waitsFor = ticket;
    return send({ kind: "preview_grant", ticket, params });
  }

  /**
   * What a grant would do. One about a limit or an amount that is no longer in the form is dropped.
   */
  grantPreviewed(ticket: Ticket, preview: GrantProposalView, now: number): Reaction {
    const open = this.confirming;
    if (open?.waitsFor === ticket) {
      open.waitsFor = null;
      open.since = now;
      open.limit = { ...open.limit, preview };
    }
    return NOTHING;
  }

  grantUnpreviewed(ticket: Ticket, error: ProtocolError): Reaction {
    const open = this.confirming;
    if (open?.waitsFor === ticket) {
      open.waitsFor = null;
      open.limit = { ...open.limit, unread: unreadSays("the limit", error) };
    }
    return NOTHING;
  }

  /**
   * Opens the confirmation of `option`. A withheld one asks the daemon first, because what withholds
   * it can be gone: a person who edits the configuration gets `rebind` back.
   */
  private pressOption(option: string, now: number, goesOnWith: NextPick | null = null): Reaction {
    const decision = this.decisionInTheBox();
    const view = decision && this.desks.get(decision)?.view;
    const entry = view ? view.menu.find((held) => held.option === option) : null;
    if (!decision || !view || !entry) return NOTHING;
    this.done = [];
    if (!entry.offered) {
      const ticket = this.ticket();
      this.askedAgain = { ticket, option };
      return this.askForDecision(ticket, decision);
    }
    const revision = this.held?.revision ?? null;
    this.confirming = {
      ...confirmingOf({ kind: "answer", decision, option }, revision, now, goesOnWith),
      chose: offerOf(view, option),
    };
    return all(this.readWithTheWords(), focus("confirmation"));
  }

  /** The answer to a press on a withheld option. */
  private withheldRead(option: string, now: number): Reaction {
    const decision = this.decisionInTheBox();
    const view = decision ? this.desks.get(decision)?.view : null;
    const entry = view?.menu.find((held) => held.option === option);
    if (!entry) return NOTHING;
    if (entry.offered) return this.pressOption(option, now);
    const reason = entry.not_offered_reason ?? "it is off";
    this.done = [caution(`${entry.label} is unavailable: ${reason}`)];
    return NOTHING;
  }

  /**
   * Asks what the words that go with the answer would do: where each one goes, and what an amount
   * adds. While a note is on its way it asks nothing: a read that got there first would stand for a
   * run that the note is about to move, whichever decision the note is of.
   */
  private readWithTheWords(): Reaction {
    const chosen = this.chosenEntry();
    if (!chosen || !this.confirming) return NOTHING;
    const { decision, entry } = chosen;
    if ([...this.desks.values()].some((desk) => desk.notesSent.size > 0)) return NOTHING;
    const { text, notes } = this.whatGoes(decision, entry);
    const ticket = this.ticket();
    this.confirming.waitsFor = ticket;
    const params = {
      run_id: this.id,
      decision_id: decision,
      // The daemon said already what the amount it proposes adds.
      ...(text !== null && text !== entry.grant?.amount ? { text } : {}),
      ...(notes.length > 0 ? { notes } : {}),
    };
    return send({ kind: "read_decision", ticket, params });
  }

  /** A note got its answer. The confirmation that waited for it is read. */
  private readOnceTheNotesArrive(): Reaction {
    const open = this.confirming;
    const waited = open && isUnread(open) && open.waitsFor === null && open.outdated === null;
    return waited ? this.readWithTheWords() : NOTHING;
  }

  /** The text and the notes that go with an answer. A grant's text is its amount. */
  private whatGoes(
    decision: string,
    entry: DecisionMenuEntry,
  ): { text: string | null; notes: PartNote[] } {
    if (!entry.grant) return this.wordsFor(decision, entry);
    return { text: this.amountField(decision)?.text.trim() || null, notes: [] };
  }

  /** The option about to be signed, as last read. */
  private chosenEntry(): { decision: string; entry: DecisionMenuEntry; view: DecisionView } | null {
    const { asks, shown } = this.confirming ?? {};
    if (asks?.kind !== "answer") return null;
    const { decision, option } = asks;
    const view = shown ?? this.desks.get(decision)?.view;
    const entry = view?.menu.find((held) => held.option === option);
    return view && entry ? { decision, entry, view } : null;
  }

  /**
   * What the daemon says that the amount a person wrote would do. Only the confirmation's own read
   * says it, because the one the desk holds can be about another amount.
   */
  private writtenAmount(): WrittenAmount | null {
    const open = this.confirming;
    if (open && raisesALimit(open)) {
      return isWorded(open.limit) ? null : (open.limit.preview?.written ?? null);
    }
    if (!open?.shown) return null;
    return this.chosenEntry()?.entry.grant?.written ?? null;
  }

  private confirmationRead(confirming: Confirming, view: DecisionView, now: number): Reaction {
    const { asks } = confirming;
    if (asks.kind !== "answer") return NOTHING;
    const offer = offerOf(view, asks.option);
    confirming.waitsFor = null;
    confirming.since = now;
    confirming.shown = view;
    // `Read again` forgets what was chosen, so whatever it reads is what is on offer.
    confirming.chose ??= offer;
    this.closeUnlessOffered(offer, view, asks.option);
    return this.confirming && waitsForItsRun(this.confirming, this.held) ? this.readRun() : NOTHING;
  }

  /** A read of `decision` arrived beside the confirmation's own. */
  private theOfferMayHaveChanged(decision: string) {
    const { asks } = this.confirming ?? {};
    if (asks?.kind !== "answer" || asks.decision !== decision) return;
    const view = this.desks.get(decision)?.view ?? null;
    this.closeUnlessOffered(offerOf(view, asks.option), view, asks.option);
  }

  private closeUnlessOffered(offer: string | null, view: DecisionView | null, option: string) {
    if (!this.confirming || this.isSigning() || this.confirming.chose === null) return;
    const offered = view?.menu.find((entry) => entry.option === option)?.offered;
    if (offer === null || offer !== this.confirming.chose || !offered) {
      this.confirming = null;
      this.done = [caution("What this answer does changed. Read it and choose again.")];
    }
  }

  /**
   * The run has another revision. What it no longer allows closes. What is being sent moves the run by
   * itself.
   */
  private theRunMoved(now: number) {
    const { confirming } = this;
    if (!confirming || this.isSigning()) return;
    // The run it waited for is here, and what the run says of it shows from now on.
    if (revisionOf(confirming) === this.held?.revision) confirming.since = now;
    const { asks } = confirming;
    const applies =
      asks.kind === "answer" ? this.openDecisions().includes(asks.decision) : this.allows(asks.act);
    if (applies && (!confirming.with || this.waitsFor(confirming.with))) return;
    this.confirming = null;
    this.done = this.whyItCannotBeSigned(asks);
  }

  private whyItCannotBeSigned(asks: Asking): readonly TonedLine[] {
    if (asks.kind !== "answer") return [caution("The run moved on, and this no longer applies.")];
    // The answer that closed it can be the one signed here.
    if (this.waitsForItsEnd(asks.decision)) return [];
    const ended = this.closedWithItsRun(asks.decision);
    return [caution(ended ? "The run ended before you signed." : ALREADY_ANSWERED)];
  }

  /**
   * Whether nobody knows yet what became of an answer to `decision` this window sent: it is on its
   * way, or its connection dropped and the decision closed. After a reload the thread can come before
   * the run, which says whether it did.
   */
  private waitsForItsEnd(decision: string): boolean {
    if (this.beingSigned() === decision) return true;
    const went = !!this.desks.get(decision)?.went;
    return went && (this.held === null || this.isAnswered(decision));
  }

  /** Somebody's answer closed it. */
  private isAnswered(decision: string): boolean {
    return !!this.held?.decisions.find(({ id }) => id === decision)?.resolved_option;
  }

  /** The run ended, and nobody had answered `decision`. */
  private closedWithItsRun(decision: string): boolean {
    return this.held !== null && isFinal(this.held) && !this.isAnswered(decision);
  }

  /**
   * Nobody knows what happened to what was on its way. What the daemon did is known, and the thread that was
   * to tell it does not come.
   */
  private theLinkDropped() {
    if (this.leftAt() !== null) this.leaveWhatIsDone();
    const dropped: ProtocolError = { code: "unavailable", problem: DROPPED };
    const { confirming } = this;
    if (confirming) {
      const { signed, asks, waitsFor, limit } = confirming;
      if (asks.kind === "act" && waitsFor !== null) {
        confirming.limit = { ...limit, unread: unreadSays("the limit", dropped) };
      } else if (asks.kind === "answer" && isUnread(confirming)) {
        confirming.outdated ??= unreadSays("the decision", dropped);
      }
      confirming.waitsFor = null;
      if (signed) {
        confirming.signed = null;
        confirming.outdated = NOBODY_KNOWS;
        confirming.refused = DROPPED;
        if (signed.words) this.leavesTheBoxUnsent(signed.words, DROPPED);
      }
    }
    if (this.startsAFollowUp) this.done = [bad(DROPPED)];
    this.startsAFollowUp = false;
    this.askedAgain = null;
    for (const { next } of this.nextModels) {
      next.close();
      next.connectionDropped();
    }
    for (const message of this.outgoing_) {
      if (message.state.kind === "sending") message.state = { kind: "not_sent", reason: DROPPED };
    }
    for (const desk of this.desks.values()) {
      for (const note of desk.keeping) note.refused ??= DROPPED;
      desk.notesSent.clear();
      if (desk.went) desk.went.ticket = null;
    }
  }

  private isSigning(): boolean {
    return Boolean(this.confirming?.signed);
  }

  private beingSigned(): string | null {
    const asks = this.isSigning() ? this.confirming?.asks : null;
    return asks?.kind === "answer" ? asks.decision : null;
  }

  /**
   * Leaves the confirmation. One whose answer is on its way stays until it comes. Whether the box is
   * there.
   */
  private backToTheBox(): boolean {
    if (this.isSigning()) return false;
    this.confirming = null;
    this.closeThePicker();
    return true;
  }

  private readAgain(now: number): Reaction {
    const { confirming } = this;
    if (!confirming || this.link.kind !== "online" || this.isSigning()) return NOTHING;
    if (this.whyReadAgain(confirming) === null) return NOTHING;
    this.confirming = {
      ...confirmingOf(confirming.asks, this.held?.revision ?? null, now, confirming.with),
      // The grant nobody knows about may have moved the limit.
      limit: { ...confirming.limit, preview: null, unread: null },
    };
    return all(this.readWithTheWords(), this.previewTheGrant());
  }

  /** Why nobody signs `open` before reading it again. */
  private whyReadAgain(open: Confirming): string | null {
    if (isOutrun(open, this.held)) return MOVED;
    const outdated = open.outdated ?? open.limit.unread;
    if (outdated !== null) return outdated;
    const gaveUp = waitsForItsRun(open, this.held) && this.runReading.idle;
    return gaveUp && this.unread.run ? unreadSays("the run", this.unread.run) : null;
  }

  private setLimit(cap: CapKind, step: string | null): Reaction {
    const open = this.confirming;
    if (!open) return NOTHING;
    const { limit } = open;
    const node = belongsToRun(cap) ? null : step;
    if (limit.cap === cap && limit.node === node) return NOTHING;
    // An amount in one unit says nothing in another. Of another step it still does.
    open.limit = limitOf(cap, node, limit.cap === cap ? limit.amount : null);
    return this.previewTheGrant();
  }

  private setAmount(amount: string): Reaction {
    const open = this.confirming;
    if (open && raisesALimit(open)) {
      open.limit = { ...open.limit, amount };
      return this.previewTheGrant();
    }
    const decision = open ? null : this.decisionInTheBox();
    if (decision) this.desk(decision).amount = amount;
    return NOTHING;
  }

  private leewayAct(act: LeewayAct): Reaction {
    const decision = this.confirming ? null : this.decisionInTheBox();
    const desk = decision ? this.desks.get(decision) : null;
    const approval = desk?.view?.approval;
    if (!desk || !approval) return NOTHING;
    if (act.kind === "show") {
      desk.leewayIsOpen = act.open;
    } else if (approval.options.some(({ choice, blocked }) => choice === act.choice && !blocked)) {
      desk.picked = act.choice;
    }
    return NOTHING;
  }

  /** What they picked for the plan that `option` of `view` approves. */
  private pickedWith(view: DecisionView, option: string): LeewayOption | null {
    const approval = approvedBy(view, option);
    return (approval && this.desks.get(view.id)?.pickedOf(approval)) ?? null;
  }

  private confirm(now: number): Reaction {
    const { confirming } = this;
    const confirmation = this.confirmation(now);
    if (!confirming || !confirmation || confirmation.blocked !== null) return NOTHING;
    const act = confirming.asks.kind === "act" ? confirming.asks.act : null;
    const words = act?.kind === "interrupt" ? this.messageTo(act.session) : null;
    const call = this.whatItSends(confirming, words);
    if (!call) return NOTHING;
    confirming.refused = null;
    confirming.signed = {
      it: { ...confirmation, blocked: "Sending…", refused: null, sending: true },
      words,
      left: null,
    };
    return send(call);
  }

  /**
   * An answer and a resume ask for their early answer: the daemon drives the run on, and the
   * window goes on with the person. `words` go with an interrupt.
   */
  private whatItSends(confirming: Confirming, words: Outgoing | null): Call | null {
    const { asks, limit, with: goesOnWith } = confirming;
    const run_id = this.id;
    const early = { return_after_commit: true };
    const model = goesOnWith ? { model: goesOnWith.pick } : {};
    if (asks.kind === "answer") {
      const chosen = this.chosenEntry();
      const desk = this.desks.get(asks.decision);
      if (!chosen || !desk) return null;
      const { text, notes } = this.whatGoes(asks.decision, chosen.entry);
      const answers = desk.answersToSend();
      const picked = this.pickedWith(chosen.view, asks.option);
      return this.sendAnswer({
        run_id,
        decision_id: asks.decision,
        option: asks.option,
        ...(text !== null ? { text } : {}),
        ...(Object.keys(answers).length > 0 ? { answers } : {}),
        ...(notes.length > 0 ? { notes } : {}),
        ...(picked ? { outside_plan: picked.value } : {}),
        ...model,
        expected_revision: revisionOf(confirming),
        supports_criterion_scopes: true,
        ...early,
      });
    }
    const { act } = asks;
    switch (act.kind) {
      case "interrupt": {
        const params = words && this.sends(words);
        return { kind: "interrupt", params: params ?? { run_id, session_id: act.session } };
      }
      case "stop":
      case "close":
        return { kind: act.kind, params: { run_id } };
      case "resume":
        return { kind: "resume", params: { run_id, ...model, ...early } };
      case "resume_from_checkpoint":
        return { kind: "resume", params: { run_id, ...early } };
      case "delete":
        return { kind: "delete", params: { run_id, force: this.held?.status === "stopped" } };
      case "raise_limit": {
        const node = limit.node === null ? {} : { node: limit.node };
        return {
          kind: "grant",
          params: { run_id, cap: limit.cap, amount: sentBy(limit), ...node },
        };
      }
      case "start_over": {
        const params = this.nextRun();
        return params && { kind: "start", params };
      }
    }
  }

  private sendAnswer(params: DecisionResolveParams): Call {
    const ticket = this.ticket();
    this.desk(params.decision_id).went = { params, ticket };
    return { kind: "resolve", ticket, params };
  }

  /**
   * Sends again every answer the connection dropped with, once its decision is closed. The daemon
   * alone can tell it from somebody else's, and an answer to a closed decision signs nothing.
   */
  private askAfterAnswers(): Reaction {
    if (!this.open || !this.held || this.link.kind !== "online") return NOTHING;
    const lost = [...this.desks].flatMap(([decision, { went }]) =>
      went?.ticket === null && this.waitsForItsEnd(decision) ? [went.params] : [],
    );
    return { ...NOTHING, send: lost.map((params) => this.sendAnswer(params)) };
  }

  private answeredWith(ticket: Ticket): string | null {
    const waits = [...this.desks].find(([, { went }]) => went?.ticket === ticket);
    return waits?.[0] ?? null;
  }

  /**
   * The answer is recorded, by this call or by the one the connection dropped with. The box goes on to
   * whoever comes next.
   */
  answered(ticket: Ticket, result: DecisionResolveResult, now: number): Reaction {
    const decision = this.answeredWith(ticket);
    if (decision === null) return this.runRead(result.run, now);
    const applied: TonedLine[] = [
      ...(result.rebound ?? []).map((change) => `Applied ${formatAgentProfileChange(change)}`),
      ...(result.granted ? [result.granted] : []),
      ...goesOnWith(result.picked),
    ].map(good);
    applied.push(...(result.warnings ?? []).map(caution));
    if (this.beingSigned() !== decision) {
      this.done = [...this.done, ...applied];
      this.theAnswerIsIn(decision);
      return this.runRead(result.run, now);
    }
    const { asks } = this.confirming ?? {};
    const retries = asks?.kind === "answer" && asks.option === RETRY;
    if (retries && result.run.status === "stopped") applied.push(plain(RETRY_WAITS));
    this.done = applied;
    return this.runActed(result.run, now);
  }

  /**
   * The daemon refused an answer. When it is the one the connection dropped with, sent again,
   * somebody else's closed the decision.
   */
  answerRefused(ticket: Ticket, error: ProtocolError): Reaction {
    const decision = this.answeredWith(ticket);
    if (decision === null) return NOTHING;
    if (this.beingSigned() === decision) {
      this.desk(decision).went = null;
      return this.refused(error);
    }
    const reason = error.code === "conflict" ? ANSWERED_BEFORE : presentInline(error);
    this.theDecisionIsOver(decision, null, reason);
    this.done = [...this.done, caution(ALREADY_ANSWERED)];
    return NOTHING;
  }

  granted(result: RunGrantResult, now: number): Reaction {
    this.done = [good(result.granted)];
    return this.runActed(result.run, now);
  }

  resumed({ run, model, warnings = [] }: RunResumeResult, now: number): Reaction {
    this.done = [...goesOnWith(model).map(good), ...warnings.map(caution)];
    return this.runActed(run, now);
  }

  /** What was signed is done, and left the run at `run`. */
  runActed(run: RunView, now: number): Reaction {
    if (this.confirming?.signed) this.confirming.signed.left = run.revision;
    const reads = this.runRead(run, now);
    return all(reads, this.goOnOnceTold());
  }

  private leftAt(): number | null {
    return this.confirming?.signed?.left ?? null;
  }

  /**
   * Goes on from what the daemon did once the thread tells the run as it was left. With no thread on its way
   * there is nothing to wait for.
   */
  private goOnOnceTold(): Reaction {
    const left = this.leftAt();
    if (left === null) return NOTHING;
    const told = this.thread_ !== null && this.thread_.revision >= left;
    return told || this.threadReading.idle ? this.leaveWhatIsDone() : NOTHING;
  }

  /** The confirmation had the keyboard and is gone, so the box takes it. */
  private leaveWhatIsDone(): Reaction {
    const { asks } = this.confirming ?? {};
    this.confirming = null;
    if (asks?.kind === "answer") this.theAnswerIsIn(asks.decision);
    // Whatever the box held, it says now that the run is stopped.
    else if (asks?.act.kind === "stop") this.chosen = null;
    return focus("text");
  }

  /**
   * What went with the answer to `decision` leaves the window with it. What stayed out of it is still
   * the person's.
   */
  private theAnswerIsIn(decision: string) {
    const went = this.desks.get(decision)?.went?.params ?? null;
    this.theDecisionIsOver(decision, went, "You signed without it.");
  }

  /** The agent ended its turn, with the words that went. */
  interrupted(): Reaction {
    const { asks, signed } = this.confirming ?? {};
    const act = asks?.kind === "act" && signed?.left === null ? asks.act : null;
    if (act?.kind !== "interrupt") return this.readThread();
    this.confirming = null;
    this.drafts.delete(keyOf({ kind: "session", session: act.session }));
    return all(focus("text"), this.readThread());
  }

  deleted(): Reaction {
    this.confirming = null;
    this.open = false;
    return { ...NOTHING, open: { kind: "runs" } };
  }

  /**
   * The daemon refused what was signed, a follow-up or a refresh. What the person wrote stays. A refusal
   * because the run moved leaves only reading it again.
   */
  refused(error: ProtocolError): Reaction {
    const { confirming } = this;
    if (confirming?.signed?.left === null) {
      const behind = error.code === "conflict";
      confirming.signed = null;
      confirming.outdated = behind ? MOVED : null;
      confirming.refused = presentInline(error);
      const { asks } = confirming;
      if (asks.kind === "act" && asks.act.kind === "start_over") this.followUpRefused = true;
      return behind ? this.readRun() : NOTHING;
    }
    const followUp = this.startsAFollowUp;
    this.followUpRefused ||= followUp;
    this.startsAFollowUp = false;
    const line = followUp ? inlineText(presentStartError(error)) : presentInline(error);
    this.done = [bad(line)];
    return NOTHING;
  }

  private confirmation(now: number): Confirmation | null {
    const { confirming, held: run } = this;
    if (confirming?.signed) return confirming.signed.it;
    if (!confirming || !run) return null;
    const { asks } = confirming;
    const says =
      asks.kind === "act"
        ? this.actSays(asks.act, run, confirming, now)
        : this.answerSays(run, confirming);
    if (!says) return null;
    const armedAt = confirming.since + ARMED_AFTER_MS;
    return {
      kind: "confirming",
      title: "",
      lines: [],
      uncheckedInputs: {},
      answers: [],
      notes: [],
      granted: null,
      acknowledge: null,
      limit: null,
      confirm: "",
      endsSomething: false,
      ...says,
      signs: signs(run, revisionOf(confirming)),
      blocked: this.blocked(confirming, now, armedAt),
      armedAt,
      readsAgain: this.whyReadAgain(confirming) !== null,
      refused: confirming.refused,
      sending: false,
    };
  }

  private blocked(open: Confirming, now: number, armedAt: number): string | null {
    const stops = this.linkLine()?.text ?? this.whyReadAgain(open);
    if (stops) return stops;
    if (isUnread(open) || waitsForItsRun(open, this.held)) {
      return "Reading what follows from it…";
    }
    const written = this.writtenAmount();
    if (open.asks.kind === "answer") {
      const desk = this.desks.get(open.asks.decision);
      const missing = desk?.missing() ?? [];
      if (missing.length > 0) {
        const questions = counted(missing.length, "required question", "required questions");
        const texts = missing.map((asked) => asked.text).join(" ");
        return `Answer ${questions} first: ${texts}`;
      }
      if (written?.kind === "refused") return written.reason;
      if (!open.accepted && desk && desk.unopened().length > 0) {
        return "Open the places left, or say that you go on without them.";
      }
    } else if (written?.kind === "refused") {
      return written.reason;
    } else if (raisesALimit(open) && !sentBy(open.limit)) {
      return "Say how much to add.";
    }
    return now < armedAt ? "Arming confirmation…" : null;
  }

  private answerSays(run: RunView, open: Confirming): Partial<Confirmation> | null {
    const chosen = this.chosenEntry();
    const desk = chosen && this.desks.get(chosen.decision);
    if (!chosen || !desk) return null;
    const { decision, entry, view } = chosen;
    const { text, notes } = this.whatGoes(decision, entry);
    const amount = this.writtenAmount();
    let label = amount?.kind === "grants" ? amount.label : this.nameOf(decision, entry);
    if (entry.to_node != null && (text !== null || notes.length > 0)) {
      label = returnWithNote(view) ?? label;
    }
    const granted = this.grantedBy(entry, text);
    // Who may not see prices is not told the amount. The name of the answer says its share.
    const adds = amount?.kind === "refused" || granted ? null : (text ?? entry.grant?.amount);
    const lines = whatFollows(view, entry, run, adds || null);
    const picked = this.pickedWith(view, entry.option);
    if (picked) lines.push(plain(howFarSays(picked.how_far)));
    if (open.with) lines.push(reaches(open.with));
    const others = this.openDecisions().length - 1;
    if (others > 0) {
      const more = counted(others, "more decision", "more decisions");
      lines.push(plain(`The run still needs ${more}.`));
    }
    lines.push(...this.whereItGoes(decision, view, entry, { text, notes }));
    if (entry.to_node == null) {
      for (const { severity, summary, id } of openMajorFindings(view)) {
        lines.push(bad(`Accepts ${severity} as it is: ${summary} (${id}).`));
      }
    }
    const refused = desk.keeping.filter((note) => note.refused !== null);
    const stay = this.aside(decision).length + refused.length;
    if (stay === 1) {
      lines.push(caution("One private note stays here. Go back to send it with your answer."));
    } else if (stay > 1) {
      const notes = counted(stay, "private note", "private notes");
      lines.push(caution(`${notes} stay here. Go back to send them with your answer.`));
    }
    const unopened = desk.unopened();
    const places = counted(unopened.length, "place", "places");
    return {
      title: `Confirm: ${open.with ? `Continue with ${open.with.name}` : label}`,
      confirm: open.with ? "Continue" : label,
      lines,
      uncheckedInputs: view.operation_inputs ?? {},
      answers: desk.answersSaid(),
      notes: open.shown ? notesGoing(entry, view, text, notes) : [],
      granted,
      acknowledge:
        unopened.length > 0
          ? {
              heading: `You have not opened ${places}`,
              places: unopened,
              words: "I understand unopened places remain and want to sign anyway.",
              accepted: open.accepted,
            }
          : null,
    };
  }

  /** Where the answer `entry` leaves the limit, with `amount` as the person wrote it. */
  private grantedBy({ grant }: DecisionMenuEntry, amount: string | null): Granted | null {
    if (!grant || LIMITS[grant.cap].measure === null) return null;
    const written = this.writtenAmount();
    switch (written?.kind) {
      case "refused":
        return null;
      case "grants":
        return grantedOf(grant, written);
      default:
        return amountFieldOf(grant, amount).granted;
    }
  }

  /** What becomes of a text that is no note, or that nothing goes with the answer. */
  private whereItGoes(
    decision: string,
    view: DecisionView,
    entry: DecisionMenuEntry,
    { text, notes }: { text: string | null; notes: readonly PartNote[] },
  ): TonedLine[] {
    const routes = entry.note_routing ?? [];
    if (entry.grant) {
      return this.wordsFor(decision, entry).text === null
        ? []
        : [caution("What you wrote is not sent. A grant carries only its amount.")];
    }
    if (text === null) {
      // A note on its way has no route until the daemon says where it goes.
      const onItsWay = !!this.desks.get(decision)?.notesSent.size;
      const carries = routes.length > 0 || notes.length > 0 || onItsWay;
      return entry.to_node != null && !carries
        ? [caution("Nothing goes with it. The agent only learns that you sent it back.")]
        : [];
    }
    if (routes.some((to) => to.part.kind === "decision")) return [];
    return view.kind === "gate"
      ? [caution("What you wrote is kept with your answer. No agent reads it.")]
      : [plain("What you wrote goes with your answer.")];
  }

  private actSays(act: RunAct, run: RunView, open: Confirming, now: number): Partial<Confirmation> {
    const short = shortRunId(run.id);
    const wrote = (at: string) => !!this.drafts.get(at)?.text.trim();
    switch (act.kind) {
      case "interrupt": {
        const lines = [plain("The agent ends its current turn. The run stays open.")];
        if (wrote(keyOf({ kind: "session", session: act.session }))) {
          lines.push(plain("What you wrote goes with it."));
        }
        return {
          title: "Interrupt this turn?",
          confirm: "Interrupt turn",
          endsSomething: true,
          lines,
        };
      }
      case "stop":
        return {
          title: "Stop this run?",
          confirm: "Stop run",
          endsSomething: true,
          lines: [plain("This interrupts active work. Any open decision stays pending.")],
        };
      case "resume": {
        const lines = [
          plain(
            "This continues the same run and can spend more tokens. Start over to test a new commit.",
          ),
          ...(open.with ? [reaches(open.with)] : []),
        ];
        const again = run.limit_reached ? stopsAgain(run.limit_reached, now) : null;
        if (again) lines.push(caution(again));
        if (wrote(NEXT)) {
          lines.push(caution("What you wrote does not go with it. Start over to send it."));
        }
        if (open.with) {
          return { title: `Continue with ${open.with.name}?`, confirm: "Continue", lines };
        }
        const word = this.resumeWord(run);
        return {
          title: `${word} on this commit?`,
          confirm: word === "Resume" ? "Resume run" : word,
          lines,
        };
      }
      case "resume_from_checkpoint": {
        const lost = run.worker_recovery;
        const digest = (lost?.checkpoint_digest ?? "").slice(0, SHORT_DIGEST_CHARS);
        const lines = [plain(`Another worker goes on from checkpoint ${digest}.`)];
        if (lost?.interrupted_non_repeatable) {
          lines.push(
            caution("A step that must not run twice was interrupted. Check what it did first."),
          );
        }
        return { title: "Resume from checkpoint?", confirm: RESUME_FROM_CHECKPOINT, lines };
      }
      case "close":
        return {
          title: `Close run ${short}?`,
          confirm: "Close run",
          endsSomething: true,
          lines: [
            plain(
              "Terminates live sessions and removes the run worktree and exclusively owned local branch.",
            ),
            plain("The recorded history stays available."),
          ],
        };
      case "delete": {
        const stopped = run.status === "stopped";
        const lines = [
          plain(
            "Permanently deletes the event log, snapshots, worktrees, and unreferenced blobs for this run.",
          ),
        ];
        if (stopped) {
          lines.push(
            bad(
              "This run is still stopped and resumable. Deleting it discards its worktree and branch permanently.",
            ),
          );
        }
        return {
          title: `Delete run ${short}?`,
          confirm: stopped ? "Force delete stopped run" : "Delete run",
          endsSomething: true,
          lines,
        };
      }
      case "raise_limit": {
        const lines: TonedLine[] = [];
        const { cap, node, preview } = open.limit;
        if (preview?.now) {
          const whose = node === null ? "This run" : `A session of ${node}`;
          lines.push(plain(`${whose} has used ${preview.now.amount}.`));
        }
        if (run.status === "stopped") {
          lines.push(plain("After a grant the run stays stopped. Resume it separately."));
        }
        return {
          title: belongsToRun(cap) ? "Raise the limit of this run" : "Raise a limit",
          confirm: grantLabel(open.limit),
          lines,
          limit: limitForm(run, open.limit),
        };
      }
      case "start_over": {
        const from = this.addressees.find(({ to }) => to.kind === "next_run")?.note;
        return {
          title: "Start over?",
          confirm: "Start over",
          lines: [
            plain(`Starts another run with what you wrote.${from ? ` ${from}.` : ""}`),
            plain("This run stays stopped, as it is."),
          ],
        };
      }
    }
  }

  // What the agents say.

  private sessionsListenedTo(): readonly string[] {
    return [...this.listening].flatMap(([session, { open }]) => (open ? [session] : []));
  }

  private readVoice(session: string): Reaction {
    const listening = this.listening.get(session);
    if (!this.open || !listening?.open || !listening.reading.ask()) return NOTHING;
    return send({ kind: "read_voice", params: { run_id: this.id, session_id: session } });
  }

  voiceRead(
    asked: RunVoiceParams,
    page: {
      readonly items: readonly VoiceMessage[];
      readonly next_cursor?: string | null | undefined;
    },
    now: number,
  ): Reaction {
    const listening = this.listening.get(asked.session_id);
    if (!listening) return NOTHING;
    listening.unread = null;
    const cursor = page.next_cursor ?? null;
    if (asked.before != null) {
      if (asked.before === listening.earlier) listening.readBack(page.items, cursor);
      return NOTHING;
    }
    listening.heardAt = now;
    listening.isRead = true;
    listening.read(page.items, cursor);
    return listening.reading.done() ? this.readVoice(asked.session_id) : NOTHING;
  }

  voiceUnread(asked: RunVoiceParams, error: ProtocolError): Reaction {
    const listening = this.listening.get(asked.session_id);
    if (!listening) return NOTHING;
    listening.unread = error;
    if (asked.before != null) {
      listening.readsEarlier = false;
      return NOTHING;
    }
    return listening.reading.done() ? this.readVoice(asked.session_id) : NOTHING;
  }

  /**
   * A live frame of the topic `run:<id>/voice`. One of a row that is closed is let go: the daemon
   * keeps it. Whoever starts to listen first gets again what was said before, so a frame is as old
   * as it says and not as when it came.
   */
  heard(frame: VoiceMessage, now: number): Reaction {
    const listening = this.listening.get(frame.session_id);
    if (listening?.open) {
      listening.heardAt = now;
      listening.spokeAt = Math.max(listening.spokeAt ?? 0, frame.at);
      listening.hear(frame);
    }
    return NOTHING;
  }

  /** The server says frames were lost on the way here. */
  lagged(): Reaction {
    return all(...this.sessionsListenedTo().map((session) => this.readVoice(session)));
  }

  /** Reads again every open row whose agent works and went silent, or that misses something. */
  private readTheSilent(now: number): Reaction {
    const works = new Set(this.held?.sessions.filter(({ active }) => active).map(({ id }) => id));
    const behind = this.sessionsListenedTo().filter((session) => {
      const listening = this.listening.get(session);
      return (
        listening?.reading.idle &&
        works.has(session) &&
        (now - listening.heardAt >= SILENT_AFTER_MS || listening.missesSome)
      );
    });
    return all(...behind.map((session) => this.readVoice(session)));
  }

  /**
   * What a row shows of `session`, oldest first. `row` has the sessions that it shows one after the
   * other, `session` among them. Only who can write a configuration chooses who takes over.
   */
  talk(row: readonly string[], session: string): readonly TalkLine[] {
    const conversation = conversationOf(this.held?.sessions ?? [], session);
    if (!conversation) return this.said(session).map(beforeItsRun);
    const ofIt = row.filter((id) => conversation.some((turn) => turn.session.id === id));
    const said = ofIt.flatMap((of) => this.said(of).map((it, at) => saidThere(of, at, it)));
    const has = (id: string) => row.includes(id);
    // A relay of an earlier row goes before the first thing said in this one.
    const placeOfRelay = (of: string) => (has(of) ? of : said[0]?.session);
    const chooses = this.may("config.save");
    return inARow(conversation, said, has).flatMap((line): TalkLine[] => {
      if (line.kind === "relay") {
        const isHere = placeOfRelay(line.session) === session;
        return isHere ? [{ ...line, listOf: chooses ? line.listOf : null }] : [];
      }
      const { entry, author, along } = line;
      if (entry.session !== session) return [];
      const by = isSigned(entry.said) && !author.isPick ? author.name : null;
      return [{ kind: "said", said: entry.said, by, along }];
    });
  }

  private said(session: string): readonly Said[] {
    return this.listening.get(session)?.said() ?? [];
  }

  /**
   * The last thing that `session` said, by its `seq`, or 0. `null` until it is read, each time that
   * its row opens.
   */
  lastSaid(session: string): number | null {
    const listening = this.listening.get(session);
    return listening?.isRead ? listening.last : null;
  }

  /** Whether there is more before the first row, for `read_further_back`. */
  goesFurtherBack(session: string): boolean {
    return !!this.listening.get(session)?.earlier;
  }

  /** Why what `session` said could not be read. What was read before stays. */
  voiceProblem(session: string): string | null {
    const unread = this.listening.get(session)?.unread;
    return unread ? unreadSays("what it said", unread) : null;
  }

  liveLine(session: string, now: number): LiveLine | null {
    const listening = this.listening.get(session);
    if (!listening || listening.spokeAt === null) return null;
    const frame = listening.lastCall;
    return {
      does: frame?.tool_call ? doing(frame.tool_call, statusOf(frame.kind)) : "",
      beat: beat(listening.spokeAt, now),
    };
  }

  // The side chat.

  private chatAct(act: ChatAct): Reaction {
    switch (act.kind) {
      case "open":
        this.chatOpen = true;
        return all(focus("chat_text"), this.chatWakes());
      case "close":
        this.chatOpen = false;
        this.chatWaits = false;
        // Back to the box, whatever it holds.
        return focus(this.confirming ? "confirmation" : "text");
      case "write":
        this.chatText = act.text;
        return NOTHING;
      case "about":
        this.chatOpen = true;
        this.chatAbout = act.place;
        return all(focus("chat_text"), this.chatWakes());
      case "drop_about":
        this.chatAbout = null;
        return focus("chat_text");
      case "ask": {
        const typed = this.chatText.trim();
        const reaction = this.ask(typed || (this.questionOfThePlace() ?? ""), true);
        if (reaction.send.length > 0) this.chatText = "";
        return reaction;
      }
      case "suggest":
        return this.ask(act.question, true);
      case "stop":
        return this.answering && this.link.kind === "online"
          ? send({ kind: "stop_chat", params: this.thisRun() })
          : NOTHING;
      case "ask_again": {
        const exchange = this.chat?.exchanges.find(({ id }) => id === act.id);
        if (!exchange || !canAskAgain(exchange)) return NOTHING;
        return this.askAbout(exchange.question, null, exchange.about ?? null);
      }
      case "use_draft":
        return this.takeDraft(act.id);
    }
  }

  private get answering(): boolean {
    return this.asked !== null || this.chat?.exchanges.at(-1)?.state.kind === "answering";
  }

  /**
   * Asks the side chat what is written in the run's box and empties it. When the chat cannot take it
   * yet, the words wait in the chat's own box.
   */
  private askAside(): Reaction {
    const draft = this.draftInTheBox();
    if (!draft) return NOTHING;
    const question = draft.text.trim();
    draft.text = "";
    delete draft.audience;
    this.chatOpen = true;
    const reaction = this.ask(question, false);
    if (reaction.send.length > 0) return reaction;
    const held = this.chatText.trimEnd();
    this.chatText = held.trim() ? `${held}\n${question}` : question;
    return all(focus("chat_text"), this.chatWakes());
  }

  private ask(question: string, aboutThePlace: boolean): Reaction {
    if (!question || this.chatOff() !== null) return NOTHING;
    const place = aboutThePlace ? this.chatAbout : null;
    if (aboutThePlace) this.chatAbout = null;
    return this.askAbout(question, place, place && referenceTo(place, this.entries));
  }

  private askAbout(question: string, place: Quoted | null, about: RunReference | null): Reaction {
    if (this.chatOff() !== null) return NOTHING;
    this.chatProblem = null;
    this.asked = { question, place, about, after: newestIn(this.chat), lost: false };
    const params = { run_id: this.id, question, ...(about ? { about } : {}) };
    return all(send({ kind: "ask", params }), focus("chat_text"));
  }

  /** What a place asks by itself, when the person writes nothing. */
  private questionOfThePlace(): string | null {
    if (!this.chatAbout) return null;
    const choice = referenceTo(this.chatAbout, this.entries).to.kind === "choice";
    return choice ? "Why not the alternatives?" : "What does this do?";
  }

  questionTaken(chat: SideChat): Reaction {
    this.asked = null;
    return this.chatRead(chat);
  }

  /** The daemon did not take the question. It goes back to its box, with why. */
  questionRefused(error: ProtocolError): Reaction {
    this.chatProblem = error;
    this.giveTheQuestionBack();
    return NOTHING;
  }

  /**
   * The chat as the daemon has it: what `side_chat.get` and `side_chat.stop` answer. One that lacks a
   * question this window shows is older and is dropped.
   */
  chatRead(chat: SideChat): Reaction {
    this.chatWaits = false;
    if (newestIn(chat) >= newestIn(this.chat)) {
      if (this.asked?.lost) {
        const last = chat.exchanges.at(-1);
        const arrived = newestIn(chat) > this.asked.after && last?.question === this.asked.question;
        if (arrived) this.asked = null;
        else this.giveTheQuestionBack();
      }
      this.chatProblem = null;
      if (chat.unavailable && !this.chat?.unavailable) {
        for (const draft of this.drafts.values()) {
          if (isAnAgent(draft.to) && this.asksInChat(draft)) {
            draft.audience = "side_chat";
          }
        }
      }
      this.chat = chat;
    }
    return this.chatWakes();
  }

  /** The chat could not be read. What it showed stays. */
  chatUnread(error: ProtocolError): Reaction {
    this.chatWaits = false;
    this.chatProblem = error;
    if (this.asked?.lost) this.giveTheQuestionBack();
    return NOTHING;
  }

  /** A question that did not arrive goes back over what was begun since. */
  private giveTheQuestionBack() {
    if (!this.asked) return;
    const { question, place } = this.asked;
    this.chatText = this.chatText.trim() ? `${question}\n${this.chatText}` : question;
    this.chatAbout ??= place;
    this.asked = null;
  }

  /** The daemon suggests questions by the moment of the run, and the thread says when it changes. */
  private theChatFollowsTheMoment(before: RunThread | null): Reaction {
    if (before && before.moment !== this.thread_?.moment) this.chatOfAnEarlierMoment = true;
    return this.chatWakes();
  }

  /**
   * Reads the chat when what it holds is not of now or a question was lost, and waits for the answer
   * being written.
   */
  private chatWakes(): Reaction {
    const rests = !this.open || !this.chatOpen || this.chatWaits || this.link.kind !== "online";
    const held = this.asked?.lost || this.chatOfAnEarlierMoment ? null : this.chat;
    if (rests || this.asked?.lost === false || (held && !this.answering)) return NOTHING;
    this.chatWaits = true;
    this.chatOfAnEarlierMoment = false;
    const params = { run_id: this.id, ...(held ? { after: held.mark } : {}) };
    return send({ kind: "read_chat", params });
  }

  /** What taking a draft does and what it says afterwards, by what the box takes. */
  private draftGoes(): { readonly label: string; readonly used: string } | null {
    switch (this.addressee()?.to.kind) {
      case "decision":
        return { label: "Add to my note", used: "Added to your note" };
      case "session":
      case "next_agent":
        return {
          label: `Draft it for ${this.agentInTheBox()}`,
          used: "Left in the message box",
        };
      case "next_run":
        return { label: "Use it for a follow-up", used: "Left as the next request" };
      default:
        return null;
    }
  }

  private takeDraft(id: number): Reaction {
    const words = this.chat?.exchanges.find((exchange) => exchange.id === id)?.draft;
    const goes = this.draftGoes();
    if (!words || !goes || this.used.has(id) || !this.backToTheBox()) return NOTHING;
    const draft = this.draftInTheBox();
    if (draft) append(draft, words);
    this.used.set(id, goes.used);
    return focus("text");
  }

  get sideChatIsOpen(): boolean {
    return this.chatOpen;
  }

  private chatOff(): string | null {
    if (!this.may("side_chat.ask") && !this.chat) {
      return "You can read this run. Asking about it spends tokens.";
    }
    const link = this.linkLine();
    if (link) return link.text;
    const refusal = this.chat?.unavailable;
    if (refusal) return `${refusal.message} ${refusal.fix}`;
    return this.answering ? "It is still answering." : null;
  }

  /**
   * The exchanges, with the run's moment wherever it changed between two of them, and once more after
   * the last when the run moved since.
   */
  sideChat(): readonly ChatRow[] {
    const rows: ChatRow[] = [];
    let at: string | null = null;
    for (const exchange of this.chat?.exchanges ?? []) {
      if (at !== null && at !== exchange.moment) {
        rows.push({ kind: "moment", words: exchange.moment });
      }
      at = exchange.moment;
      rows.push({ kind: "exchange", ...this.exchangeView(exchange) });
    }
    const moment = this.thread_?.moment;
    if (at !== null && moment !== undefined && moment !== at) {
      rows.push({ kind: "moment", words: moment });
    }
    if (this.asked) {
      rows.push({
        kind: "exchange",
        id: null,
        about: this.asked.about?.label ?? null,
        question: this.asked.question,
        reading: "Reading the run",
        by: null,
        answer: "",
        cites: [],
        draft: null,
        used: null,
        problem: null,
        stops: false,
        asksAgain: false,
        copies: false,
      });
    }
    return rows;
  }

  private exchangeView(exchange: SideChatExchange): ExchangeView {
    const { state, answer } = exchange;
    const used = this.used.get(exchange.id) ?? null;
    const ended = state.kind !== "answering";
    const problem = () => {
      if (state.kind === "failed") return `${state.reason} ${state.fix}`;
      return state.kind === "stopped" ? "You stopped it." : null;
    };
    return {
      id: exchange.id,
      about: exchange.about?.label ?? null,
      question: exchange.question,
      reading: !ended && !answer ? `Reading ${state.reading ?? "the run"}` : null,
      by: this.chat && writtenIn(this.chat, exchange),
      answer,
      cites: exchange.cites,
      draft: exchange.draft && ended && !used ? (this.draftGoes()?.label ?? null) : null,
      used,
      problem: problem(),
      stops: !ended && this.link.kind === "online",
      asksAgain: canAskAgain(exchange) && this.chatOff() === null,
      copies: ended && answer !== "",
    };
  }

  chatBox(): ChatBox {
    const off = this.chatOff();
    const question = this.questionOfThePlace();
    const suggestions = question ? [question] : (this.chat?.suggestions ?? []);
    return {
      about: this.chatAbout && placeLabel(this.chatAbout),
      text: this.chatText,
      placeholder: "Ask about this run…",
      suggestions: off === null ? suggestions.slice(0, SUGGESTIONS_SHOWN) : [],
      off: off ?? (this.chatProblem ? presentInline(this.chatProblem) : null),
      canAsk: off === null && (this.chatText.trim() !== "" || this.chatAbout !== null),
      cost: this.chat && chatCostOf(this.chat),
    };
  }

  // Over a reload.

  /**
   * What the person wrote and nobody knows to have arrived, for the page to keep. `null` when there is
   * nothing. What is on its way is held as the connection that drops with the page leaves it.
   */
  written(): Written | null {
    const words = this.confirming?.signed?.words;
    const drafts = [...this.drafts].filter(
      ([at, draft]) => at !== words?.to && (!isUnused(draft) || draft.aside.length > 0),
    );
    const answers = [...this.desks].flatMap(([decision, desk]) => {
      const { answers, unsent, amount, picked, went } = desk;
      const keeping = desk.keeping.map(({ ticket: _, ...note }) => ({
        ...note,
        refused: note.refused ?? DROPPED,
      }));
      const wrote = answers.size > 0 || amount !== null || picked !== null;
      const holds = wrote || keeping.length > 0 || went;
      const said = Object.fromEntries(answers);
      const kept = { answers: said, unsent, amount, picked, keeping, went: went?.params ?? null };
      return holds ? [[decision, kept] as const] : [];
    });
    const outgoing = [...this.outgoing_, ...(words ? [words] : [])];
    const notSent = outgoing.map(({ ticket: _, state, ...message }) => ({
      ...message,
      reason: state.kind === "not_sent" ? state.reason : DROPPED,
    }));
    const { unansweredStart: start, chatText: text, chatAbout: about, asked } = this;
    const question = text.trim() || about || asked ? { text, about, asked } : null;
    const nothing = !drafts.length && !answers.length && !notSent.length && !start && !question;
    if (nothing) return null;
    const kept = Object.fromEntries(drafts);
    return {
      drafts: kept,
      chosen: this.chosen && kept[this.chosen]?.audience ? this.chosen : null,
      answers: Object.fromEntries(answers),
      notSent,
      start,
      question,
    };
  }

  /** Starts a new window from what `written` gave before the page reloaded. */
  restore({ drafts, chosen, answers, notSent, start, question }: Written) {
    this.chosen = chosen ?? null;
    for (const { reason, ...message } of notSent) {
      const state = { kind: "not_sent" as const, reason };
      this.outgoing_.push({ ...message, ticket: this.ticket(), state });
    }
    for (const [at, draft] of Object.entries(drafts)) {
      // A tab that was open over an update can hold a draft from before the card had links.
      this.drafts.set(at, { ...draft, marked: draft.marked ?? [] });
    }
    for (const [decision, written] of Object.entries(answers)) {
      const desk = this.desk(decision);
      for (const [asked, words] of Object.entries(written.answers)) desk.answers.set(asked, words);
      desk.unsent = written.unsent;
      desk.amount = written.amount;
      desk.picked = written.picked ?? null;
      desk.keeping = written.keeping.map((note) => ({ ...note, ticket: this.ticket() }));
      desk.went = written.went && { params: written.went, ticket: null };
    }
    this.unansweredStart = start;
    if (!question) return;
    this.chatText = question.text;
    this.chatAbout = question.about;
    this.asked = question.asked && { ...question.asked, lost: true };
  }
}
