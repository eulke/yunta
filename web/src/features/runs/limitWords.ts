// What a run that reached a limit waits for. Apart from the window, because the Inbox says it too and
// its page loads none of the window.

import type { LimitReachedView } from "../../protocol/generated";
import { due } from "./timeWords";

/** When a limit that counts by day or by month has room again. `null` for one a person raises. */
export function startsAgain({ room }: LimitReachedView, now: number): string | null {
  if (room.kind !== "next_period") return null;
  return room.starts_at > now
    ? `It starts again ${due(room.starts_at, now)}.`
    : "It started again, so the run can go on.";
}
