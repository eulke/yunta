import { useCallback, useMemo } from "react";
import { type ChosenLines, CodeDiffViewer, wordsOf } from "../../../components/CodeDiffViewer";
import type { CodeRow } from "../../../lib/diff";
import { partKey } from "../../../lib/format";
import type { Part } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { BASE_LINES, type Chosen } from "./evidence";
import { Note, PlaceActs, useNotesOn } from "./PlaceActs";

/** Lines of code a person quotes and asks about, with the notes on them. */
export function QuotableCode({
  path,
  rows,
  folds,
  isChange = false,
  part,
  document,
  block,
  chosen,
}: {
  path: string;
  rows: readonly CodeRow[];
  folds: "unchanged" | "helpers";
  isChange?: boolean;
  part: Part;
  document: string | null;
  /** Its name in the address, among the blocks of the evidence. */
  block: string;
  /** What is chosen in it. */
  chosen: Chosen | null;
}) {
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
  const notes = useNotesOn(part);
  const noteOn = useCallback(
    ({ base, number }: CodeRow) => {
      const here = base ? [] : notes.filter(({ passage }) => passage?.end === number);
      return here.length > 0 ? here.map((note) => <Note key={note.words} note={note} />) : null;
    },
    [notes],
  );
  return (
    <>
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
      {notes
        .filter(({ passage }) => passage === null)
        .map((note) => (
          <Note key={note.words} note={note} />
        ))}
    </>
  );
}
