import { Sign } from "../../../components/count/Sign";
import type { Marked } from "../../../lib/marks";

/** How something goes: the sign for who sees it, and its word for who hears it. */
export function Mark({ of: { mark, word }, plain = false }: { of: Marked; plain?: boolean }) {
  return (
    <span className="run-mark">
      <Sign of={mark} plain={plain} />
      <span className="sr-only">{word}</span>
    </span>
  );
}
