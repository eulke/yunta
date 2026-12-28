import { useCallback, useMemo } from "react";
import { type ChosenLines, CodeDiffViewer, wordsOf } from "../../../components/CodeDiffViewer";
import { useCodeReader } from "../../../lib/codeReader";
import { type Code, type CodeRow, type ReadCode, readCode } from "../../../lib/diff";
import { partKey } from "../../../lib/format";
import type { Part } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { BASE_LINES, type Chosen } from "./evidence";
import { Note, PlaceActs, useNotesOn } from "./PlaceActs";

interface Quotable {
  path: string;
  part: Part;
  document: string | null;
  /** Its name in the address, among the blocks of the evidence. */
  block: string;
  chosen: Chosen | null;
}

/** Lines of code a person quotes and asks about, with the notes on them. Not the notes on all of
 * `part`, which can be shown in more than one of these. */
export function QuotableCode({ code, ...quotable }: Quotable & { code: Code }) {
  const reader = useCodeReader();
  const { path } = quotable;
  // The same lines until they are others: everything painted under them follows.
  const { kind } = code;
  const held = code.kind === "change" ? code.lines : code.text;
  const from = code.kind === "planned" ? code.from : 1;
  // biome-ignore lint/correctness/useExhaustiveDependencies: these three are what `code` is
  const read = useMemo(
    () => (reader ? readCode(path, code, reader) : null),
    [reader, path, kind, held, from],
  );
  if (!read) {
    return (
      <p role="status" className="run-quiet">
        Reading the code…
      </p>
    );
  }
  return <QuotableLines {...quotable} read={read} isChange={kind === "change"} />;
}

function QuotableLines({
  path,
  read: { rows, folds },
  isChange,
  part,
  document,
  block,
  chosen,
}: Quotable & { read: ReadCode; isChange: boolean }) {
  const { choose } = useRunScreen();
  const lines = useMemo<ChosenLines | null>(
    () => (chosen ? { base: chosen.block === BASE_LINES, passage: chosen.passage } : null),
    [chosen],
  );
  const onChoose = useCallback(
    (next: ChosenLines | null) =>
      choose(next && { block: next.base ? BASE_LINES : block, passage: next.passage }),
    [choose, block],
  );
  // The same place until it is another one: what stands under a line paints the whole block.
  const at = partKey(part);
  // biome-ignore lint/correctness/useExhaustiveDependencies: `at` is what tells one part from another
  const under = useMemo(() => {
    if (!lines) return null;
    const { base: removed, passage } = lines;
    return <PlaceActs place={{ part, passage, document, removed, words: wordsOf(lines, rows) }} />;
  }, [at, document, lines, rows]);
  const notes = useNotesOn(part, document);
  const noteOn = useCallback(
    ({ base, number }: CodeRow) => {
      const here = base ? [] : notes.filter(({ passage }) => passage?.end === number);
      return here.length > 0 ? here.map((note) => <Note key={note.words} note={note} />) : null;
    },
    [notes],
  );
  return (
    <CodeDiffViewer
      path={path}
      rows={rows}
      folds={folds}
      isChange={isChange}
      chosen={lines}
      onChoose={onChoose}
      under={under}
      noteOn={noteOn}
    />
  );
}
