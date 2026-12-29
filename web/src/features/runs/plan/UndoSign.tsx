import { Lock, Undo2 } from "lucide-react";
import type { UndoLook } from "../../../protocol/generated";

/** How far something goes back: the words beside it say it too. */
export function UndoSign({ undo }: { undo: UndoLook }) {
  const Sign = undo === "never" ? Lock : Undo2;
  return <Sign aria-hidden className="plan-undo" data-undo={undo} />;
}
