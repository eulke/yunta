import { ChevronsUpDown, Columns2, Rows2 } from "lucide-react";
import {
  Fragment,
  type KeyboardEvent,
  type MouseEvent,
  memo,
  type ReactNode,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { Fold } from "../lib/codeReader";
import {
  type CodeEntry,
  type CodePair,
  type CodeRow,
  foldRows,
  type InlineRange,
  isFold,
  sideBySide,
} from "../lib/diff";
import { inferLanguageFromPath } from "../lib/format";
import { type HighlightedToken, highlightCodeLines } from "../lib/highlighter";
import type { Passage } from "../protocol/generated";
import "./CodeDiffViewer.css";

/** The width of the block from which a change reads side by side, in pixels: two columns of code. */
const SIDE_BY_SIDE = 1_024;
/**
 * The lines painted as one piece. A browser skips the pieces out of sight, and one per line costs
 * more than it saves.
 */
const PIECE = 60;

/** Lines a person points at. `base` when they are ones a run took out, by their number there. */
export interface ChosenLines {
  readonly base: boolean;
  readonly passage: Passage;
}

export interface CodeDiffViewerProps {
  /** Names the block and tells its language. */
  path: string;
  rows: readonly CodeRow[];
  /** What rests folded of the rows, counted from 1, while the ones it gets stay in sight. */
  folds: (inSight: readonly number[]) => readonly Fold[];
  /** Whether it can stand side by side: the lines of a change. */
  isChange?: boolean;
  chosen: ChosenLines | null;
  onChoose: (chosen: ChosenLines | null) => void;
  /** What stands under the last chosen line. */
  under: ReactNode;
  /** What stands under a line by itself: the note on it. */
  noteOn?: (row: CodeRow) => ReactNode;
}

/**
 * Lines of code a person reads, points at and copies. Each number is a button; the arrows go from
 * one to the next, and Shift, or `Extend the choice` under a finger, takes in the lines between.
 */
export const CodeDiffViewer = memo(function CodeDiffViewer({
  path,
  rows,
  folds,
  isChange = false,
  chosen,
  onChoose,
  under,
  noteOn,
}: CodeDiffViewerProps) {
  const block = useRef<HTMLElement>(null);
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set());
  const [extends_, setExtends] = useState(false);
  const { wide, split, setSplit } = useSideBySide(block, isChange);
  const tokens = useTokens(path, rows);

  const entries = useMemo(() => {
    // A person chose it, or it has a note.
    const inSight = rows.flatMap((row, at) => (isIn(chosen, row) || noteOn?.(row) ? [at + 1] : []));
    return foldRows(rows, folds(inSight));
  }, [rows, folds, chosen, noteOn]);

  // Lines that an address or a citation chose come into sight. The ones a person points at are.
  const chosenHere = useRef<ChosenLines | null>(null);
  useLayoutEffect(() => {
    if (!chosen || chosen === chosenHere.current) return;
    const at = block.current?.querySelector(`[data-line="${nameOf(chosen, "start")}"]`);
    at?.scrollIntoView?.({ block: "center" });
  }, [chosen]);

  const choose = (row: CodeRow, extending: boolean) => {
    setExtends(false);
    const from = chosen?.base === row.base ? chosen.passage : null;
    const passage =
      extending && from
        ? { start: Math.min(from.start, row.number), end: Math.max(from.end, row.number) }
        : { start: row.number, end: row.number };
    const again = !extending && from?.start === row.number && from.end === row.number;
    const next = again ? null : { base: row.base, passage };
    chosenHere.current = next;
    onChoose(next);
  };

  const line = (row: CodeRow | null, side: "left" | "right" | "whole") => (
    <Line
      row={row}
      side={side}
      isChange={isChange}
      chosen={row !== null && isIn(chosen, row)}
      tokens={row ? tokens?.get(row) : undefined}
    />
  );
  const after = (row: CodeRow | null) =>
    row ? (
      <>
        {chosen && isIn(chosen, row) && row.number === chosen.passage.end ? (
          <div className="code-under">
            {under}
            <button
              type="button"
              className="code-extend"
              aria-pressed={extends_}
              onClick={() => setExtends(!extends_)}
            >
              {extends_ ? "Choose the other end" : "Extend the choice"}
            </button>
          </div>
        ) : null}
        {noteOn?.(row)}
      </>
    ) : null;

  const flat = entries.flatMap((entry): CodeEntry[] =>
    isFold(entry) && opened.has(entry.id) ? [...entry.rows] : [entry],
  );
  const press = (event: MouseEvent) => {
    const at = event.target instanceof Element ? event.target.closest("[data-line]") : null;
    const row = at && rows.find((one) => rowName(one) === at.getAttribute("data-line"));
    // A press that ends a selection of text is no choice of a line.
    if (!row || row.kind === "hunk" || window.getSelection()?.toString()) return;
    choose(row, event.shiftKey || extends_);
  };
  const keys = (event: KeyboardEvent) => {
    const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
    if (step === 0 || !(event.target instanceof HTMLButtonElement)) return;
    const numbers = [...(block.current?.querySelectorAll<HTMLElement>(".code-number") ?? [])];
    const at = numbers.indexOf(event.target);
    const next = numbers[at + step];
    if (at < 0 || !next) return;
    event.preventDefault();
    next.focus();
    if (event.shiftKey) next.dispatchEvent(new globalThis.MouseEvent("click", EXTENDS));
  };

  return (
    <section ref={block} className="code-block" aria-label={path}>
      {wide ? (
        <fieldset className="code-layout" aria-label="Layout of the change">
          <button type="button" aria-pressed={!split} onClick={() => setSplit(false)}>
            <Rows2 aria-hidden />
            Unified
          </button>
          <button type="button" aria-pressed={split} onClick={() => setSplit(true)}>
            <Columns2 aria-hidden />
            Side by side
          </button>
        </fieldset>
      ) : null}
      {/* biome-ignore lint/a11y/noStaticElementInteractions: the number of a line is its button, and a press on its text is a shorter way to it */}
      <div className="code-lines" onClick={press} onKeyDown={keys}>
        {piecesOf(flat).map((piece) => (
          <div key={keyOf(piece[0])} className="code-piece">
            {piece.map((entry) =>
              isFold(entry) ? (
                <button
                  key={keyOf(entry)}
                  type="button"
                  className="code-fold"
                  onClick={() => setOpened(new Set([...opened, entry.id]))}
                >
                  <ChevronsUpDown aria-hidden />
                  {entry.says}
                </button>
              ) : split ? null : (
                <Fragment key={keyOf(entry)}>
                  {line(entry, "whole")}
                  {after(entry)}
                </Fragment>
              ),
            )}
            {split
              ? pairsOf(piece).map((pair) => (
                  <Fragment key={pairName(pair)}>
                    <div className="code-pair">
                      {line(pair.left, "left")}
                      {line(pair.right, "right")}
                    </div>
                    {after(pair.left)}
                    {pair.right === pair.left ? null : after(pair.right)}
                  </Fragment>
                ))
              : null}
          </div>
        ))}
      </div>
    </section>
  );
});

/** What the chosen lines say. */
export function wordsOf(chosen: ChosenLines, rows: readonly CodeRow[]): string {
  return rows
    .filter((row) => isIn(chosen, row))
    .map(({ text }) => text)
    .join("\n");
}

const EXTENDS: MouseEventInit = { bubbles: true, shiftKey: true };

function isIn(chosen: ChosenLines | null, { kind, base, number }: CodeRow): boolean {
  if (!chosen || kind === "hunk" || base !== chosen.base) return false;
  return number >= chosen.passage.start && number <= chosen.passage.end;
}

/** The name of a line in the block: two of them can have one number, one of them at the base. */
function rowName({ base, number }: Pick<CodeRow, "base" | "number">): string {
  return base ? `base:${number}` : String(number);
}

function nameOf({ base, passage }: ChosenLines, end: "start" | "end"): string {
  return rowName({ base, number: passage[end] });
}

function keyOf(entry: CodeEntry | undefined): string {
  if (!entry) return "";
  return isFold(entry) ? `fold:${entry.id}` : rowName(entry);
}

function pairName({ left, right }: CodePair): string {
  return `${left ? rowName(left) : ""}|${right ? rowName(right) : ""}`;
}

function piecesOf(entries: readonly CodeEntry[]): CodeEntry[][] {
  const pieces: CodeEntry[][] = [];
  for (let at = 0; at < entries.length; at += PIECE) pieces.push(entries.slice(at, at + PIECE));
  return pieces;
}

function pairsOf(piece: readonly CodeEntry[]): CodePair[] {
  return sideBySide(piece.filter((entry): entry is CodeRow => !isFold(entry)));
}

function useSideBySide(block: React.RefObject<HTMLElement | null>, isChange: boolean) {
  const [wide, setWide] = useState(false);
  const [split, setSplit] = useState(true);
  useLayoutEffect(() => {
    const { current } = block;
    if (!current || !isChange) return;
    const measure = () => setWide(current.clientWidth >= SIDE_BY_SIDE);
    measure();
    const sizes = new ResizeObserver(measure);
    sizes.observe(current);
    return () => sizes.disconnect();
  }, [block, isChange]);
  return { wide, split: wide && split, setSplit };
}

/** The colors of the code, which arrive after its text. */
function useTokens(
  path: string,
  rows: readonly CodeRow[],
): ReadonlyMap<CodeRow, readonly HighlightedToken[]> | null {
  const [tokens, setTokens] = useState<{
    readonly of: readonly CodeRow[];
    readonly byRow: ReadonlyMap<CodeRow, readonly HighlightedToken[]>;
  } | null>(null);
  useEffect(() => {
    let left = false;
    const texts = rows.map(({ text }) => text);
    void highlightCodeLines(texts, inferLanguageFromPath(path)).then((lines) => {
      if (left) return;
      setTokens({ of: rows, byRow: new Map(rows.map((row, at) => [row, lines[at] ?? []])) });
    });
    return () => {
      left = true;
    };
  }, [path, rows]);
  return tokens?.of === rows ? tokens.byRow : null;
}

const SIGNS = { added: "+", removed: "−", context: "", hunk: "" } as const;
const SIGN_WORDS = { added: "Added line", removed: "Removed line", context: "Line", hunk: "" };

const Line = memo(function Line({
  row,
  side,
  isChange,
  chosen,
  tokens,
}: {
  row: CodeRow | null;
  side: "left" | "right" | "whole";
  isChange: boolean;
  chosen: boolean;
  tokens: readonly HighlightedToken[] | undefined;
}) {
  if (!row) return <div className="code-line" data-kind="nothing" />;
  const { kind, text } = row;
  const number = side === "left" ? (row.old ?? row.number) : row.number;
  const indent = /^\s*/.exec(text)?.[0].length ?? 0;
  if (kind === "hunk") {
    return (
      <div className="code-line" data-kind="hunk">
        <span />
        <span />
        <code>{text}</code>
      </div>
    );
  }
  return (
    <div className="code-line" data-kind={kind} data-chosen={chosen} data-line={rowName(row)}>
      <button
        type="button"
        className="code-number"
        aria-pressed={chosen}
        aria-label={`${SIGN_WORDS[kind]} ${number}`}
      >
        {number}
      </button>
      <span aria-hidden={!isChange} className="code-sign">
        {SIGNS[kind]}
      </span>
      {/* What wraps goes under the code of its line, not under its margin. */}
      <code style={{ paddingLeft: `${indent}ch`, textIndent: `-${indent}ch` }}>
        <Colored text={text} tokens={tokens} emphasis={row.emphasis} />
      </code>
    </div>
  );
});

function Colored({
  text,
  tokens,
  emphasis,
}: {
  text: string;
  tokens: readonly HighlightedToken[] | undefined;
  emphasis: InlineRange | undefined;
}) {
  if (text === "") return " ";
  const pieces: ReactNode[] = [];
  let at = 0;
  for (const { content, color } of tokens?.length
    ? tokens
    : [{ content: text, color: undefined }]) {
    const end = at + content.length;
    const from = Math.min(Math.max(emphasis?.start ?? end, at), end);
    const to = Math.min(Math.max(emphasis?.end ?? end, from), end);
    const style = color ? { color } : undefined;
    const part = (start: number, stop: number) => content.slice(start - at, stop - at);
    if (from > at) pieces.push(<Piece key={at} style={style} text={part(at, from)} />);
    if (to > from) {
      pieces.push(
        <mark key={`mark:${from}`} style={style}>
          {part(from, to)}
        </mark>,
      );
    }
    if (end > to) pieces.push(<Piece key={`after:${to}`} style={style} text={part(to, end)} />);
    at = end;
  }
  return pieces;
}

function Piece({ style, text }: { style: { color: string } | undefined; text: string }) {
  return style ? <span style={style}>{text}</span> : text;
}
