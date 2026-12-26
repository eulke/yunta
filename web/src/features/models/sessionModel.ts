// What people read of the model of a session: the one a person picked, and who answered.
//
// Nobody picked the model that a CLI puts in the place of a session's own, so whatever names the
// model of a session says its own one, and beside it a sentence for each other one that answered.
// An answer that another model wrote says so on itself, and keeps saying it whatever runs later.
//
// `crates/render/src/session_model.rs` writes the same words for every other program. Both are
// held by the cases of `crates/testkit/data/session_model_words.json`.

import type {
  ReceiptSession,
  RelayCause,
  SessionView,
  StandInView,
  VoiceMessage,
} from "../../protocol/generated";
import { modelWords } from "./model";

export interface SessionModelWords {
  /**
   * `Fable 5.2 · High`, and for the fallback of a role what it runs in place of:
   * `GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota`.
   */
  readonly pick: string;
  /**
   * One sentence for each model its CLI put in its place, without the full stop:
   * `Opus 4.8 took over, because Fable 5.2 did not answer`.
   */
  readonly others: readonly string[];
}

/** The model of a session, or of a session as a receipt keeps it, in words. */
export function sessionModelWords(
  session: Pick<SessionView, "model_name" | "effort" | "took_over"> &
    Pick<ReceiptSession, "stand_in" | "earlier_stand_ins">,
): SessionModelWords {
  const { model_name: name, effort, took_over, stand_in, earlier_stand_ins = [] } = session;
  const pick = modelWords({ name, effort });
  const says = (it: StandInView, did: string) =>
    `${modelWords({ name: it.model_name, effort: it.effort })} ${did}${it.because ? because(it.from, it.because) : ""}`;
  return {
    pick: took_over ? pick + because(took_over.from, took_over.because) : pick,
    others: [
      ...(stand_in ? [says(stand_in, "took over")] : []),
      ...earlier_stand_ins.map((it) => says(it, "answered part of it")),
    ],
  };
}

/** Who wrote an answer that was not written by the model of its session. */
export interface AnswerAuthor {
  /** `Opus 4.8`. */
  readonly name: string;
  /**
   * What follows the name: `, because Fable 5.2 did not answer` on the first answer of a
   * stretch, and `, in place of Fable 5.2` on the rest.
   */
  readonly why: string;
}

/**
 * The author of the answer `standIn` wrote, where `before` wrote the answer before it in the same
 * session. A stretch is the answers in a row that one model wrote for one reason.
 */
export function answerAuthor(standIn: StandInView, before?: StandInView | null): AnswerAuthor {
  const goesOn =
    !!before &&
    before.model_name === standIn.model_name &&
    before.from === standIn.from &&
    (before.because ?? null) === (standIn.because ?? null);
  return {
    name: standIn.model_name,
    why:
      standIn.because && !goesOn
        ? because(standIn.from, standIn.because)
        : `, in place of ${standIn.from}`,
  };
}

/** The author of each answer in `frames`, all of one session, that another model wrote. */
export function answerAuthors(frames: readonly VoiceMessage[]): Map<VoiceMessage, AnswerAuthor> {
  const authors = new Map<VoiceMessage, AnswerAuthor>();
  let before: StandInView | null | undefined;
  for (const frame of frames) {
    if (frame.kind !== "voice") continue;
    if (frame.stand_in) authors.set(frame, answerAuthor(frame.stand_in, before));
    before = frame.stand_in;
  }
  return authors;
}

/** What people read after the name of the model that stopped. */
const STOPPED: Record<RelayCause, string> = {
  flagged: "does not take requests flagged as unsafe",
  unavailable: "is not available on this account",
  overloaded: "is overloaded",
  down: "did not answer",
  out_of_quota: "ran out of quota",
  not_allowed: "is not allowed by the organization",
  could_not_start: "could not start",
};

function because(from: string, cause: RelayCause): string {
  return `, because ${from} ${STOPPED[cause]}`;
}
