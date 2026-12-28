import type { Timestamp } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { due } from "../runWindow";
import { useClock } from "../useLiveRun";

/** How long is left until `at`, while time passes. */
export function Until({ at }: { at: Timestamp }) {
  return due(at, useClock(useRunScreen().live));
}
