import { BellRing } from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { caseTitle, type InboxCase } from "./inbox";

const CaseDialog = lazy(async () => ({ default: (await import("./CaseDialog")).CaseDialog }));

function captureEditor() {
  const el = document.activeElement;
  if (!(el instanceof HTMLElement)) return null;
  const selection =
    el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement
      ? {
          start: el.selectionStart,
          end: el.selectionEnd,
          direction: el.selectionDirection,
          scroll: el.scrollTop,
        }
      : null;
  return () => {
    if (!el.isConnected) return;
    el.focus({ preventScroll: true });
    if (
      selection &&
      selection.start !== null &&
      (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement)
    ) {
      el.setSelectionRange(selection.start, selection.end, selection.direction ?? "none");
      el.scrollTop = selection.scroll;
    }
    const r = el.getBoundingClientRect();
    if (
      r.top < 52 ||
      r.bottom > window.innerHeight ||
      !el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))
    )
      el.scrollIntoView({ block: "center" });
  };
}

export function Interruption({ cases, live }: { cases: InboxCase[]; live: boolean }) {
  const incidents = cases.filter((item) => !item.decision || item.decision.kind === "failure");
  const [open, setOpen] = useState<InboxCase | null>(null);
  const restore = useRef<ReturnType<typeof captureEditor>>(null);
  const closing = useRef(false);
  const [notice, setNotice] = useState("");
  const announced = useRef(new Set<string>());
  const button = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const fresh = incidents.filter((item) => !announced.current.has(item.key));
    if (!live || !fresh.length) return;
    for (const item of fresh) announced.current.add(item.key);
    setNotice(fresh.map(caseTitle).join(". "));
  }, [incidents, live]);
  useEffect(() => {
    if (open) return;
    // Tab can cross several controls before reaching the bell.
    const remember = (event: KeyboardEvent) => {
      if (event.key !== "Tab") {
        if (event.key.length === 1 || event.key === "Backspace") restore.current = null;
        return;
      }
      if (restore.current) return;
      const el = document.activeElement;
      if (
        el instanceof HTMLTextAreaElement ||
        el instanceof HTMLInputElement ||
        (el instanceof HTMLElement && el.isContentEditable)
      )
        restore.current = captureEditor();
    };
    const clear = () => {
      restore.current = null;
    };
    document.addEventListener("pointerdown", clear, true);
    document.addEventListener("keydown", remember, true);
    return () => {
      document.removeEventListener("pointerdown", clear, true);
      document.removeEventListener("keydown", remember, true);
    };
  }, [open]);
  const show = () => {
    if (!incidents[0] || open) return;
    if (document.activeElement !== button.current) restore.current = captureEditor();
    closing.current = false;
    setOpen(incidents[0]);
  };
  return (
    <>
      <span className="sr-only" role="status" aria-live="polite">
        {incidents.length ? notice : ""}
      </span>
      {incidents.length || open ? (
        <button
          ref={button}
          type="button"
          aria-haspopup="dialog"
          title={incidents.map(caseTitle).join(" · ")}
          aria-label={`Review failures · ${incidents.length}`}
          onPointerDown={() => {
            restore.current = captureEditor();
          }}
          onClick={show}
          className="flex shrink-0 min-h-10 items-center gap-1 rounded-sm px-1.5 text-label font-medium text-tone-danger-fg hover:bg-ctrl-highlight"
        >
          <BellRing className="size-4" />
          <span className="hidden 2xl:inline">Review failures</span>
          {incidents.length || ""}
        </button>
      ) : null}
      {open ? (
        <Suspense fallback={<span role="status">Opening…</span>}>
          <CaseDialog
            item={open}
            live={live}
            choose={setOpen}
            cases={incidents}
            onCloseAutoFocus={(event) => {
              if (!restore.current) return;
              event.preventDefault();
              if (closing.current) {
                const previous = restore.current;
                restore.current = null;
                previous();
              }
            }}
            close={() => {
              closing.current = true;
              setOpen(null);
            }}
          />
        </Suspense>
      ) : null}
    </>
  );
}
