import { PlainText } from "./PlainText";
import { useRunScreen } from "./runScreen";
import type { LineTone, TonedLine } from "./runWindow";

export function Lines({ lines }: { lines: readonly TonedLine[] }) {
  return lines.map(({ tone, text, opens }) => (
    <p key={text} className="run-line" data-tone={toneOf(tone)}>
      {opens ? <OpensChange path={opens} text={text} /> : <PlainText text={text} />}
    </p>
  ));
}

/** Words that open the change of a file. */
export function OpensChange({ path, text }: { path: string; text: string }) {
  const { open } = useRunScreen();
  return (
    <button type="button" className="run-opens-change" onClick={() => open({ kind: "file", path })}>
      <PlainText text={text} />
    </button>
  );
}

function toneOf(tone: LineTone): LineTone | undefined {
  return tone === "plain" ? undefined : tone;
}
