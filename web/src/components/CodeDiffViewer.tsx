import { Columns2, MessageSquarePlus, Rows2, Trash2 } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  buildSplitDiffRows,
  buildUnifiedDiffRows,
  foldProofFileLines,
  type InlineRange,
  looksLikeUnifiedDiff,
  type UnifiedDiffRow,
} from "../lib/diff";
import { formatPassage, inferLanguageFromPath, partKey } from "../lib/format";
import { type HighlightedToken, highlightCodeLines } from "../lib/highlighter";
import type { NoteView, Part, Passage } from "../protocol/generated";
import { Button, TonePill } from "./ui";

const EMPTY_TOKENS_MAP = new Map<number, HighlightedToken[]>();

export interface CodeDiffViewerProps {
  /** Display path or title for this block. */
  path: string;
  /** Numbered lines (`[1-based lineNo, rawLine]`). */
  lines: ReadonlyArray<[number, string]>;
  /** Protocol part for inline note attachment. */
  part: Part;
  /** Existing notes already attached to this part. */
  notes: readonly NoteView[];
  /** Whether this block represents a proof file eligible for non-test helper folding. */
  foldProofHelpers?: boolean;
  /** Currently selected line range within this block (controlled from DecisionDesk). */
  selectedRange: Passage | null;
  /** Draft text for the currently open inline note composer (persisted across live updates). */
  draftText: string;
  /** Whether inline note creation is permitted (false in readonly mode or closed decision). */
  canComment: boolean;
  /** Whether a note mutation is currently in flight. */
  savingNote?: boolean;
  onSelectRange: (range: Passage | null) => void;
  onDraftChange: (text: string) => void;
  onSubmitNote: (part: Part, passage: Passage | null, text: string) => void;
  onDeleteNote?: (note: NoteView) => void;
}

function useIsWideForSplit(): boolean {
  const [wide, setWide] = useState<boolean>(() =>
    typeof window !== "undefined" ? window.innerWidth >= 1024 : true,
  );
  useEffect(() => {
    if (typeof window === "undefined") {
      return;
    }
    const mq = window.matchMedia("(min-width: 1024px)");
    const update = () => setWide(mq.matches);
    update();
    mq.addEventListener("change", update);
    return () => mq.removeEventListener("change", update);
  }, []);
  return wide;
}

function renderHighlightedWithEmphasis(
  rawText: string,
  tokens: readonly HighlightedToken[] | undefined,
  emphasis: InlineRange | undefined,
  emphasisClass: string,
) {
  if (!emphasis) {
    if (!tokens || tokens.length === 0) {
      return rawText || " ";
    }
    let offset = 0;
    return tokens.map((tok) => {
      const start = offset;
      offset += tok.content.length;
      return (
        <span key={`t-${start}`} style={tok.color ? { color: tok.color } : undefined}>
          {tok.content}
        </span>
      );
    });
  }

  // Offset-based intraline emphasis slicing cleanly across token spans.
  const sourceTokens =
    tokens && tokens.length > 0 ? tokens : [{ content: rawText, color: undefined }];
  const pieces: React.ReactNode[] = [];
  let cursor = 0;

  for (let i = 0; i < sourceTokens.length; i++) {
    const tok = sourceTokens[i];
    if (!tok) continue;
    const tokStart = cursor;
    const tokEnd = cursor + tok.content.length;
    cursor = tokEnd;

    if (tokEnd <= emphasis.start || tokStart >= emphasis.end) {
      pieces.push(
        <span key={`p-${i}`} style={tok.color ? { color: tok.color } : undefined}>
          {tok.content}
        </span>,
      );
      continue;
    }

    const beforeEnd = Math.max(0, emphasis.start - tokStart);
    const hlStart = Math.max(0, emphasis.start - tokStart);
    const hlEnd = Math.min(tok.content.length, emphasis.end - tokStart);

    if (beforeEnd > 0) {
      pieces.push(
        <span key={`pb-${i}`} style={tok.color ? { color: tok.color } : undefined}>
          {tok.content.slice(0, beforeEnd)}
        </span>,
      );
    }
    if (hlEnd > hlStart) {
      pieces.push(
        <mark
          key={`pm-${i}`}
          className={`rounded-xs px-0.5 text-inherit ${emphasisClass}`}
          style={tok.color ? { color: tok.color } : undefined}
        >
          {tok.content.slice(hlStart, hlEnd)}
        </mark>,
      );
    }
    if (hlEnd < tok.content.length) {
      pieces.push(
        <span key={`pa-${i}`} style={tok.color ? { color: tok.color } : undefined}>
          {tok.content.slice(hlEnd)}
        </span>,
      );
    }
  }
  return pieces.length > 0 ? pieces : " ";
}

function rowStyleClasses(kind: UnifiedDiffRow["kind"], marked: boolean): string {
  const base =
    kind === "added"
      ? "bg-diff-added-bg text-diff-added-fg"
      : kind === "removed"
        ? "bg-diff-removed-bg text-diff-removed-fg"
        : kind === "hunk"
          ? "bg-surface-subtle text-ink-muted"
          : "bg-surface-base text-ink-body";
  if (marked) {
    return `${base} bg-tone-warning-bg/60 border-l-[3px] border-l-tone-warning-solid`;
  }
  return `${base} border-l-[3px] border-l-transparent`;
}

export function CodeDiffViewer({
  path,
  lines,
  part,
  notes,
  foldProofHelpers = false,
  selectedRange,
  draftText,
  canComment,
  savingNote = false,
  onSelectRange,
  onDraftChange,
  onSubmitNote,
  onDeleteNote,
}: CodeDiffViewerProps) {
  const [anchor, setAnchor] = useState<{ path: string; line: number } | null>(null);
  const extending = anchor?.path === path && anchor.line === selectedRange?.start;
  const canSplit = useIsWideForSplit();
  const isDiff = useMemo(
    () => !foldProofHelpers && looksLikeUnifiedDiff(lines),
    [foldProofHelpers, lines],
  );
  const [viewMode, setViewMode] = useState<"unified" | "split">("unified");
  const effectiveMode = isDiff && canSplit ? viewMode : "unified";
  const [expandedFolds, setExpandedFolds] = useState<Set<string>>(() => new Set());
  const containerRef = useRef<HTMLDivElement>(null);
  const composerInputRef = useRef<HTMLInputElement>(null);
  const lastTriggerRef = useRef<HTMLButtonElement | null>(null);
  const hadSelectionRef = useRef<boolean>(Boolean(selectedRange));

  const lang = useMemo(() => inferLanguageFromPath(path), [path]);

  // Build rows (with proof helper folding when requested and not a diff).
  const proofEntries = useMemo(() => {
    if (!foldProofHelpers || isDiff) {
      return null;
    }
    const pinned: Array<{ start: number; end: number }> = [];
    if (selectedRange) {
      pinned.push(selectedRange);
    }
    for (const note of notes) {
      if (note.passage) {
        pinned.push(note.passage);
      }
    }
    const source = lines.map(([, text]) => text).join("\n");
    return foldProofFileLines(source, pinned, expandedFolds);
  }, [foldProofHelpers, isDiff, lines, notes, selectedRange, expandedFolds]);

  const unifiedRows = useMemo(
    () => buildUnifiedDiffRows(lines, !foldProofHelpers),
    [lines, foldProofHelpers],
  );
  const splitRows = useMemo(
    () => (effectiveMode === "split" ? buildSplitDiffRows(unifiedRows) : []),
    [effectiveMode, unifiedRows],
  );

  // Lazy syntax highlight using @shikijs/core JS regex engine.
  // Key tokens by file + content signature so switching files immediately falls back
  // to unhighlighted new text instead of rendering stale tokens from the prior file.
  const highlightKey = useMemo(() => {
    const first = unifiedRows[0]?.text ?? "";
    const last = unifiedRows.at(-1)?.text ?? "";
    return `${path}\0${lang}\0${unifiedRows.length}\0${first}\0${last}`;
  }, [path, lang, unifiedRows]);

  const [tokensState, setTokensState] = useState<{
    key: string;
    map: Map<number, HighlightedToken[]>;
  }>(() => ({ key: "", map: new Map() }));

  const tokensByLineNo = tokensState.key === highlightKey ? tokensState.map : EMPTY_TOKENS_MAP;

  useEffect(() => {
    let cancelled = false;
    const rawCodeLines = unifiedRows.map((row) => row.text);
    void highlightCodeLines(rawCodeLines, lang).then((tokenRows) => {
      if (cancelled) {
        return;
      }
      const next = new Map<number, HighlightedToken[]>();
      for (let i = 0; i < unifiedRows.length; i++) {
        const row = unifiedRows[i];
        const toks = tokenRows[i];
        if (row && toks) {
          next.set(row.lineNo, toks);
        }
      }
      setTokensState({ key: highlightKey, map: next });
    });
    return () => {
      cancelled = true;
    };
  }, [unifiedRows, lang, highlightKey]);

  // Scroll deep-linked or selected line ranges into view even on read-only or resolved decisions.
  useEffect(() => {
    if (!selectedRange) {
      return;
    }
    const target = containerRef.current?.querySelector<HTMLElement>(
      `[data-line="${selectedRange.start}"]`,
    );
    if (target && typeof target.scrollIntoView === "function") {
      target.scrollIntoView({ block: "center", behavior: "auto" });
    }
  }, [selectedRange]);

  // Focus inline composer when a line selection opens it, and restore focus to
  // the triggering line button when the composer closes.
  useEffect(() => {
    if (selectedRange && canComment) {
      hadSelectionRef.current = true;
      composerInputRef.current?.focus();
    } else if (hadSelectionRef.current) {
      hadSelectionRef.current = false;
      if (lastTriggerRef.current?.isConnected) {
        lastTriggerRef.current.focus();
      }
    }
  }, [selectedRange, canComment]);

  const handleLineClick = (
    lineNo: number,
    shiftKey: boolean,
    trigger: HTMLButtonElement | null,
  ) => {
    if (!canComment) {
      return;
    }
    if (trigger) {
      lastTriggerRef.current = trigger;
    }
    setAnchor(null);
    if (selectedRange && (shiftKey || extending)) {
      onSelectRange({
        start: Math.min(selectedRange.start, lineNo),
        end: Math.max(selectedRange.end, lineNo),
      });
      return;
    }
    if (selectedRange && selectedRange.start === lineNo && selectedRange.end === lineNo) {
      onSelectRange(null);
      return;
    }
    onSelectRange({ start: lineNo, end: lineNo });
  };

  const isLineMarked = (lineNo: number): boolean => {
    if (selectedRange && lineNo >= selectedRange.start && lineNo <= selectedRange.end) {
      return true;
    }
    return notes.some((n) => n.passage && lineNo >= n.passage.start && lineNo <= n.passage.end);
  };

  const notesEndingAt = (lineNo: number): NoteView[] =>
    notes.filter((n) => n.passage?.end === lineNo);

  const wholePartNotes = notes.filter((n) => !n.passage);

  const renderInlineComposer = () => {
    if (!selectedRange || !canComment) {
      return null;
    }
    return (
      <div className="border-y border-border-default bg-surface-raised px-3 py-2.5 font-sans">
        <form
          className="flex flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const trimmed = draftText.trim();
            if (!trimmed || extending || savingNote) {
              return;
            }
            onSubmitNote(part, selectedRange, trimmed);
          }}
        >
          <TonePill tone="neutral">{formatPassage(selectedRange)}</TonePill>
          <Button
            type="button"
            size="sm"
            variant="secondary"
            aria-pressed={extending}
            onClick={() => setAnchor(extending ? null : { path, line: selectedRange.start })}
          >
            {extending ? "Cancel range" : "Extend selection"}
          </Button>
          {extending ? (
            <span role="status" className="text-label text-ink-muted">
              Select the other line number.
            </span>
          ) : null}
          <input
            data-note-part={partKey(part)}
            ref={composerInputRef}
            type="text"
            value={draftText}
            onChange={(e) => onDraftChange(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") {
                e.stopPropagation();
                setAnchor(null);
                onSelectRange(null);
              }
            }}
            placeholder="Add a note…"
            aria-label={`Add note on ${formatPassage(selectedRange)}`}
            className="min-w-[160px] flex-1 rounded-sm border border-border-default bg-surface-base px-2.5 py-1 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
          />
          <div className="flex flex-nowrap shrink-0 items-center gap-1.5">
            <Button
              type="submit"
              variant="primary"
              size="sm"
              disabled={savingNote || extending || !draftText.trim()}
            >
              {savingNote ? "Saving…" : "Keep note"}
            </Button>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={() => {
                setAnchor(null);
                onSelectRange(null);
              }}
            >
              Cancel
            </Button>
          </div>
        </form>
      </div>
    );
  };

  const renderInlineNotes = (attached: readonly NoteView[]) => {
    if (attached.length === 0) {
      return null;
    }
    return (
      <div className="divide-y divide-border-subtle border-y border-border-default bg-surface-subtle font-sans">
        {attached.map((note) => (
          <div
            key={`${note.index}-${note.author}`}
            className="flex items-start justify-between gap-3 px-3.5 py-2 text-body"
          >
            <div className="min-w-0 space-y-0.5">
              <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
                <span className="font-medium text-ink-primary">{note.author}</span>
                {note.passage ? (
                  <span className="font-mono">{formatPassage(note.passage)}</span>
                ) : null}
                <TonePill tone="warning">{note.state.replaceAll("_", " ")}</TonePill>
              </div>
              <p className="text-body text-ink-primary whitespace-pre-wrap">{note.text}</p>
            </div>
            {canComment && onDeleteNote ? (
              <button
                type="button"
                aria-label={`Remove note ${note.index}`}
                onClick={() => onDeleteNote(note)}
                className="rounded-sm p-1 text-ink-muted hover:bg-ctrl-highlight hover:text-tone-danger-fg cursor-pointer shrink-0"
              >
                <Trash2 className="h-3.5 w-3.5" />
              </button>
            ) : null}
          </div>
        ))}
      </div>
    );
  };

  return (
    <div
      ref={containerRef}
      className="overflow-hidden rounded-md border border-border-subtle bg-surface-base"
    >
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle bg-surface-subtle px-3 py-1.5">
        <span className="font-mono text-code text-ink-primary truncate">{path}</span>
        <div className="flex items-center gap-1.5">
          {isDiff && canSplit ? (
            <fieldset
              aria-label="Diff layout"
              className="m-0 inline-flex rounded-sm border border-border-default bg-surface-base p-0.5"
            >
              <button
                type="button"
                onClick={() => setViewMode("unified")}
                aria-pressed={viewMode === "unified"}
                className={`inline-flex items-center gap-1 rounded-xs px-2 py-0.5 text-caption font-medium cursor-pointer ${
                  viewMode === "unified"
                    ? "bg-ctrl-selected text-ink-primary"
                    : "text-ink-muted hover:text-ink-primary"
                }`}
              >
                <Rows2 className="h-3.5 w-3.5" />
                Unified
              </button>
              <button
                type="button"
                onClick={() => setViewMode("split")}
                aria-pressed={viewMode === "split"}
                className={`inline-flex items-center gap-1 rounded-xs px-2 py-0.5 text-caption font-medium cursor-pointer ${
                  viewMode === "split"
                    ? "bg-ctrl-selected text-ink-primary"
                    : "text-ink-muted hover:text-ink-primary"
                }`}
              >
                <Columns2 className="h-3.5 w-3.5" />
                Split
              </button>
            </fieldset>
          ) : null}
          {canComment ? (
            <Button
              variant="ghost"
              size="sm"
              onClick={(e) => {
                lastTriggerRef.current = e.currentTarget;
                const firstCommentable =
                  unifiedRows.find((r) => r.kind !== "hunk")?.lineNo ?? lines[0]?.[0] ?? 1;
                onSelectRange({ start: firstCommentable, end: firstCommentable });
              }}
            >
              <MessageSquarePlus className="h-3.5 w-3.5" />
              Note
            </Button>
          ) : null}
        </div>
      </div>

      {wholePartNotes.length > 0 ? renderInlineNotes(wholePartNotes) : null}

      <div className="overflow-x-auto font-mono text-code">
        {proofEntries ? (
          <div className="min-w-full">
            {proofEntries.map((entry) => {
              if (entry.kind === "fold") {
                return (
                  <button
                    key={entry.id}
                    type="button"
                    onClick={() => {
                      setExpandedFolds((prev) => {
                        const next = new Set(prev);
                        next.add(entry.id);
                        return next;
                      });
                    }}
                    className="flex w-full items-center gap-3 border-l-[3px] border-l-transparent bg-surface-subtle/70 px-3 py-1 text-left text-caption text-ink-muted hover:bg-ctrl-highlight hover:text-ink-primary cursor-pointer"
                  >
                    <span className="w-10 text-right select-none">···</span>
                    <span className="truncate">
                      {entry.signature} {"{"} … {entry.lineCount} lines (L{entry.startLine}–
                      {entry.endLine}) {"}"}
                    </span>
                  </button>
                );
              }
              const marked = isLineMarked(entry.lineNo);
              const attached = notesEndingAt(entry.lineNo);
              const showComposer = selectedRange?.end === entry.lineNo;
              return (
                <div key={`pl-${entry.lineNo}`}>
                  <div
                    className={`flex items-start leading-[1.55] ${rowStyleClasses("context", marked)}`}
                  >
                    <button
                      type="button"
                      data-line={entry.lineNo}
                      disabled={!canComment}
                      onClick={(e) => handleLineClick(entry.lineNo, e.shiftKey, e.currentTarget)}
                      aria-label={`Line ${entry.lineNo}`}
                      className="w-12 min-h-8 md:min-h-6 pointer-coarse:min-h-11 shrink-0 select-none px-2 text-right text-caption text-ink-muted hover:text-ink-primary disabled:cursor-default cursor-pointer"
                    >
                      {entry.lineNo}
                    </button>
                    <pre className="m-0 flex-1 whitespace-pre px-2 py-0.5">
                      {renderHighlightedWithEmphasis(
                        entry.text,
                        tokensByLineNo.get(entry.lineNo),
                        undefined,
                        "",
                      )}
                    </pre>
                  </div>
                  {showComposer ? renderInlineComposer() : null}
                  {renderInlineNotes(attached)}
                </div>
              );
            })}
          </div>
        ) : effectiveMode === "split" ? (
          <div className="min-w-full divide-y divide-border-subtle/40">
            {splitRows.map((pair) => {
              const pairKey = `${pair.left?.lineNo ?? "x"}-${pair.right?.lineNo ?? "x"}`;
              const showComposer =
                (pair.left && selectedRange?.end === pair.left.lineNo) ||
                (pair.right && selectedRange?.end === pair.right.lineNo);
              const attached = [
                ...(pair.left ? notesEndingAt(pair.left.lineNo) : []),
                ...(pair.right && pair.right.lineNo !== pair.left?.lineNo
                  ? notesEndingAt(pair.right.lineNo)
                  : []),
              ];
              return (
                <div key={`sp-${pairKey}`}>
                  <div className="grid grid-cols-2 divide-x divide-border-subtle">
                    <SplitCell
                      row={pair.left}
                      marked={pair.left ? isLineMarked(pair.left.lineNo) : false}
                      tokens={pair.left ? tokensByLineNo.get(pair.left.lineNo) : undefined}
                      canComment={canComment}
                      onLineClick={handleLineClick}
                    />
                    <SplitCell
                      row={pair.right}
                      marked={pair.right ? isLineMarked(pair.right.lineNo) : false}
                      tokens={pair.right ? tokensByLineNo.get(pair.right.lineNo) : undefined}
                      canComment={canComment}
                      onLineClick={handleLineClick}
                    />
                  </div>
                  {showComposer ? renderInlineComposer() : null}
                  {renderInlineNotes(attached)}
                </div>
              );
            })}
          </div>
        ) : (
          <div className="min-w-full">
            {unifiedRows.map((row) => {
              const marked = isLineMarked(row.lineNo);
              const attached = notesEndingAt(row.lineNo);
              const showComposer = selectedRange?.end === row.lineNo;
              const prefix =
                row.kind === "added"
                  ? "+"
                  : row.kind === "removed"
                    ? "-"
                    : isDiff && row.kind === "context"
                      ? " "
                      : "";
              const emphasisClass =
                row.kind === "added"
                  ? "bg-diff-added-emphasis"
                  : row.kind === "removed"
                    ? "bg-diff-removed-emphasis"
                    : "";
              return (
                <div key={`u-${row.lineNo}`}>
                  <div
                    className={`group flex items-start leading-[1.55] ${rowStyleClasses(row.kind, marked)}`}
                  >
                    <button
                      type="button"
                      data-line={row.lineNo}
                      disabled={!canComment || row.kind === "hunk"}
                      onClick={(e) => handleLineClick(row.lineNo, e.shiftKey, e.currentTarget)}
                      aria-label={`Line ${row.lineNo}`}
                      className="relative w-12 min-h-8 md:min-h-6 pointer-coarse:min-h-11 shrink-0 select-none px-2 text-right text-caption text-ink-muted hover:text-ink-primary disabled:cursor-default cursor-pointer"
                    >
                      {canComment && row.kind !== "hunk" ? (
                        <span
                          aria-hidden="true"
                          className="absolute left-1 top-1/2 -translate-y-1/2 opacity-0 group-hover:opacity-100 text-tone-accent-fg font-bold"
                        >
                          +
                        </span>
                      ) : null}
                      {row.kind === "hunk" ? "…" : row.lineNo}
                    </button>
                    {prefix ? (
                      <span className="w-4 shrink-0 select-none text-center opacity-75">
                        {prefix}
                      </span>
                    ) : null}
                    <pre className="m-0 flex-1 whitespace-pre px-2 py-0.5">
                      {row.kind === "hunk"
                        ? row.text
                        : renderHighlightedWithEmphasis(
                            row.text,
                            tokensByLineNo.get(row.lineNo),
                            row.emphasis,
                            emphasisClass,
                          )}
                    </pre>
                  </div>
                  {showComposer ? renderInlineComposer() : null}
                  {renderInlineNotes(attached)}
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

function SplitCell({
  row,
  marked,
  tokens,
  canComment,
  onLineClick,
}: {
  row: UnifiedDiffRow | null;
  marked: boolean;
  tokens: readonly HighlightedToken[] | undefined;
  canComment: boolean;
  onLineClick: (lineNo: number, shiftKey: boolean, trigger: HTMLButtonElement | null) => void;
}) {
  if (!row) {
    return <div className="bg-surface-subtle/40 min-h-[1.55em]" />;
  }
  const emphasisClass =
    row.kind === "added"
      ? "bg-diff-added-emphasis"
      : row.kind === "removed"
        ? "bg-diff-removed-emphasis"
        : "";
  return (
    <div className={`flex items-start leading-[1.55] min-w-0 ${rowStyleClasses(row.kind, marked)}`}>
      <button
        type="button"
        data-line={row.lineNo}
        disabled={!canComment || row.kind === "hunk"}
        onClick={(e) => onLineClick(row.lineNo, e.shiftKey, e.currentTarget)}
        aria-label={`Line ${row.lineNo}`}
        className="w-11 min-h-8 md:min-h-6 pointer-coarse:min-h-11 shrink-0 select-none px-1.5 text-right text-caption text-ink-muted hover:text-ink-primary disabled:cursor-default cursor-pointer"
      >
        {row.kind === "hunk" ? "…" : row.lineNo}
      </button>
      <pre className="m-0 flex-1 overflow-x-auto whitespace-pre px-2 py-0.5">
        {row.kind === "hunk"
          ? row.text
          : renderHighlightedWithEmphasis(row.text, tokens, row.emphasis, emphasisClass)}
      </pre>
    </div>
  );
}
