import { defaultKeymap } from "@codemirror/commands";
import { yaml } from "@codemirror/lang-yaml";
import { HighlightStyle, syntaxHighlighting } from "@codemirror/language";
import { Compartment, EditorState, StateEffect, StateField } from "@codemirror/state";
import { Decoration, type DecorationSet, EditorView, keymap, lineNumbers } from "@codemirror/view";
import { tags as t } from "@lezer/highlight";
import { useEffect, useRef } from "react";

const setHighlightRange = StateEffect.define<{ fromLine: number; toLine: number } | null>();

const highlightedLinesField = StateField.define<DecorationSet>({
  create() {
    return Decoration.none;
  },
  update(decos, tr) {
    let next = decos.map(tr.changes);
    for (const eff of tr.effects) {
      if (eff.is(setHighlightRange)) {
        if (!eff.value) {
          next = Decoration.none;
        } else {
          const lineDeco = Decoration.line({ class: "cm-yunta-selected-node" });
          const maxLine = tr.state.doc.lines;
          const start = Math.max(1, Math.min(eff.value.fromLine, maxLine));
          const end = Math.max(start, Math.min(eff.value.toLine, maxLine));
          const items = [];
          for (let ln = start; ln <= end; ln++) {
            const lineInfo = tr.state.doc.line(ln);
            items.push(lineDeco.range(lineInfo.from));
          }
          next = Decoration.set(items);
        }
      }
    }
    return next;
  },
  provide: (f) => EditorView.decorations.from(f),
});

const surcoYamlHighlight = HighlightStyle.define([
  { tag: [t.comment, t.lineComment, t.blockComment], color: "var(--s-syntax-comment)" },
  { tag: [t.keyword, t.controlKeyword, t.operatorKeyword], color: "var(--s-syntax-keyword)" },
  { tag: [t.propertyName, t.attributeName, t.tagName], color: "var(--s-syntax-attribute)" },
  { tag: [t.string, t.special(t.string)], color: "var(--s-syntax-string)" },
  { tag: [t.number, t.bool, t.null, t.atom], color: "var(--s-syntax-number)" },
  { tag: [t.typeName, t.className], color: "var(--s-syntax-type)" },
  { tag: [t.function(t.variableName)], color: "var(--s-syntax-function)" },
]);

const surcoEditorTheme = EditorView.theme({
  "&": {
    backgroundColor: "var(--s-surface-base)",
    color: "var(--s-ink-body)",
    fontFamily: "var(--s-font-mono)",
    fontSize: "var(--s-text-code)",
    height: "100%",
  },
  ".cm-scroller": {
    overflow: "auto",
    lineHeight: "1.55",
  },
  ".cm-content": {
    caretColor: "var(--s-ink-primary)",
    padding: "8px 0",
  },
  ".cm-gutters": {
    backgroundColor: "var(--s-surface-subtle)",
    color: "var(--s-ink-muted)",
    borderRight: "1px solid var(--s-border-subtle)",
    minWidth: "40px",
  },
  ".cm-activeLine": {
    backgroundColor: "var(--s-ctrl-highlight)",
  },
  ".cm-activeLineGutter": {
    backgroundColor: "var(--s-ctrl-highlight)",
    color: "var(--s-ink-primary)",
  },
  ".cm-selectionBackground, &.cm-focused .cm-selectionBackground": {
    backgroundColor: "var(--s-ctrl-selected)",
  },
  ".cm-yunta-selected-node": {
    backgroundColor: "var(--s-ctrl-selected)",
    borderLeft: "2px solid var(--s-ctrl-selected-border)",
  },
  "&.cm-focused": {
    outline: "none",
  },
});

export interface YamlScrollRequest {
  fromLine: number;
  nonce: number;
}

export interface YamlCodeEditorProps {
  value: string;
  readOnly?: boolean;
  visible?: boolean;
  selectedRange?: { fromLine: number; toLine: number } | null;
  scrollRequest?: YamlScrollRequest | null;
  onChange: (nextValue: string) => void;
  onUndo?: () => void;
  onRedo?: () => void;
  onCursorLineChange?: (lineNo: number) => void;
}

export function YamlCodeEditor({
  value,
  readOnly = false,
  visible = true,
  selectedRange = null,
  scrollRequest = null,
  onChange,
  onUndo,
  onRedo,
  onCursorLineChange,
}: YamlCodeEditorProps) {
  const hostRef = useRef<HTMLElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const readOnlyCompRef = useRef(new Compartment());
  const syncingExternalRef = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onUndoRef = useRef(onUndo);
  onUndoRef.current = onUndo;
  const onRedoRef = useRef(onRedo);
  onRedoRef.current = onRedo;
  const onCursorRef = useRef(onCursorLineChange);
  onCursorRef.current = onCursorLineChange;
  const initialValueRef = useRef(value);
  const initialReadOnlyRef = useRef(readOnly);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const unifiedHistoryKeymap = [
      {
        key: "Mod-z",
        run: () => {
          if (onUndoRef.current) {
            onUndoRef.current();
            return true;
          }
          return false;
        },
      },
      {
        key: "Mod-Shift-z",
        run: () => {
          if (onRedoRef.current) {
            onRedoRef.current();
            return true;
          }
          return false;
        },
      },
      {
        key: "Ctrl-y",
        run: () => {
          if (onRedoRef.current) {
            onRedoRef.current();
            return true;
          }
          return false;
        },
      },
    ];

    const state = EditorState.create({
      doc: initialValueRef.current,
      extensions: [
        EditorView.contentAttributes.of({ "aria-label": "Workflow YAML" }),
        lineNumbers(),
        keymap.of([...unifiedHistoryKeymap, ...defaultKeymap]),
        yaml(),
        syntaxHighlighting(surcoYamlHighlight),
        surcoEditorTheme,
        highlightedLinesField,
        readOnlyCompRef.current.of(EditorState.readOnly.of(initialReadOnlyRef.current)),
        EditorView.updateListener.of((update) => {
          if (update.docChanged && !syncingExternalRef.current) {
            onChangeRef.current(update.state.doc.toString());
          }
          if (update.selectionSet && !syncingExternalRef.current) {
            const head = update.state.selection.main.head;
            const lineNo = update.state.doc.lineAt(head).number;
            onCursorRef.current?.(lineNo);
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: host });
    view.scrollDOM.tabIndex = 0;
    viewRef.current = view;

    return () => {
      view.destroy();
      viewRef.current = null;
    };
  }, []);

  // Dynamically reconfigure CodeMirror readOnly when role finishes loading.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: readOnlyCompRef.current.reconfigure(EditorState.readOnly.of(readOnly)),
    });
  }, [readOnly]);

  // Synchronize external structural YAML edits or unified undo/redo into CodeMirror.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const current = view.state.doc.toString();
    if (current !== value) {
      const prevHead = view.state.selection.main.head;
      const clampedHead = Math.min(prevHead, value.length);
      syncingExternalRef.current = true;
      try {
        view.dispatch({
          changes: { from: 0, to: current.length, insert: value },
          selection: { anchor: clampedHead },
        });
      } finally {
        syncingExternalRef.current = false;
      }
    }
  }, [value]);

  // Re-measure when switching back to the YAML tab without unmounting editor state.
  useEffect(() => {
    if (visible) {
      viewRef.current?.requestMeasure();
    }
  }, [visible]);

  // Highlight the selected node's line range without moving the viewport.
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({
      effects: setHighlightRange.of(selectedRange),
    });
  }, [selectedRange]);

  // Scroll once per explicit external selection request (canvas, diagnostic, or run tab).
  useEffect(() => {
    const view = viewRef.current;
    if (!view || !scrollRequest) return;
    const clamped = Math.max(1, Math.min(scrollRequest.fromLine, view.state.doc.lines));
    const linePos = view.state.doc.line(clamped).from;
    view.dispatch({
      effects: EditorView.scrollIntoView(linePos, { y: "center" }),
    });
  }, [scrollRequest]);

  return (
    <section
      ref={hostRef}
      aria-label="Workflow YAML editor"
      className="h-full min-h-[200px] w-full overflow-hidden bg-surface-base"
    />
  );
}
