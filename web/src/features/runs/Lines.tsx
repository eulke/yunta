import { PlainText } from "./PlainText";
import type { LineTone, TonedLine } from "./runWindow";

/** Lines the window says, each in the tone of what it means. */
export function Lines({ lines }: { lines: readonly TonedLine[] }) {
  return lines.map(({ tone, text }) => (
    <p key={text} className="run-line" data-tone={toneOf(tone)}>
      <PlainText text={text} />
    </p>
  ));
}

function toneOf(tone: LineTone): LineTone | undefined {
  return tone === "plain" ? undefined : tone;
}
