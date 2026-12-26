import { useRouter } from "@tanstack/react-router";
import { useEffect, useState } from "react";

/** Where a person was in the conversations of a run as a link in one took them elsewhere. */
export interface TalkPlace {
  /** The conversation, by the ID of its first session. */
  readonly talk: string;
  /** What was written and not sent, for each conversation. */
  readonly drafts: Readonly<Record<string, string>>;
  /** The relays that were open. */
  readonly opened: readonly string[];
  /** The relay whose link they took, and how far under the top of the log it stood, in pixels. */
  readonly relay: string;
  readonly top: number;
}

declare module "@tanstack/react-router" {
  interface HistoryState {
    talk?: TalkPlace | undefined;
  }
}

/**
 * The place a person left this page at, and what keeps the one they are at in the entry of the
 * history that the way back leads to. It is given back once: what they do from there is newer.
 */
export function useTalkPlace(): {
  readonly left: TalkPlace | undefined;
  readonly keep: (place: TalkPlace) => void;
} {
  const { history } = useRouter();
  const [{ left, write }] = useState(() => ({
    left: history.location.state.talk,
    write(talk: TalkPlace | undefined) {
      history.replace(history.location.href, { ...history.location.state, talk });
      // The page a link leads to in the same turn would take this entry, and the place with it.
      history.flush();
    },
  }));
  useEffect(() => {
    if (left) write(undefined);
  }, [left, write]);
  return { left, keep: write };
}
