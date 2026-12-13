import { AlertTriangle, CheckCircle2, Lock, Send } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { ErrorBanner } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import { formatPartLabel, formatPassage } from "../../lib/format";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import type { DecisionMenuEntry, DecisionView, QuestionItem } from "../../protocol/generated";
import type { DecisionPlace } from "./DecisionPlaces";

export function DecisionBar({
  decision,
  runRevision,
  noteCount,
  places,
  openedPlaces,
  missingQuestions,
  answerText,
  canResolve,
  resolving,
  resolveError,
  onAnswerTextChange,
  onJumpToQuestions,
  onJumpToPlace,
  onResolve,
  containerRef,
}: {
  decision: DecisionView;
  runRevision: number | undefined;
  noteCount: number;
  places: readonly DecisionPlace[];
  openedPlaces: readonly string[];
  missingQuestions: readonly QuestionItem[];
  answerText: string;
  canResolve: boolean;
  resolving: boolean;
  resolveError: unknown;
  onAnswerTextChange: (text: string) => void;
  onJumpToQuestions: () => void;
  onJumpToPlace: (placeId: string) => void;
  onResolve: (option: string, text: string | null) => void;
  containerRef: React.RefObject<HTMLDivElement | null>;
}) {
  const [selectedOption, setSelectedOption] = useState<string | null>(null);
  const [openedAt, setOpenedAt] = useState<{
    runRev: number | undefined;
    notes: number;
  } | null>(null);
  const [armed, setArmed] = useState(false);
  const [ackUnopened, setAckUnopened] = useState(false);
  const confirmPanelRef = useRef<HTMLDivElement>(null);

  // Reset confirmation state whenever the decision identity changes.
  // biome-ignore lint/correctness/useExhaustiveDependencies: intentional reset when navigating between decisions
  useEffect(() => {
    setSelectedOption(null);
    setOpenedAt(null);
    setArmed(false);
    setAckUnopened(false);
  }, [decision.id, decision.run]);

  const selectedEntry: DecisionMenuEntry | undefined = decision.menu.find(
    (m) => m.option === selectedOption,
  );
  const runRevChanged =
    openedAt !== null &&
    runRevision !== undefined &&
    openedAt.runRev !== undefined &&
    runRevision !== openedAt.runRev;
  const notesChanged = openedAt !== null && noteCount !== openedAt.notes;
  const staleConfirm = selectedOption !== null && (runRevChanged || notesChanged);

  // Enforce >= 400 ms arm lock and move keyboard focus when Step 2 opens.
  // Deliberately omit `runRevision` and `noteCount` from dependencies so live
  // bumps while Step 2 is open keep `openedAt` pinned and invalidate signing.
  useEffect(() => {
    if (!selectedOption) {
      setArmed(false);
      setAckUnopened(false);
      return;
    }
    setArmed(false);
    setAckUnopened(false);
    confirmPanelRef.current?.focus();
    const timer = setTimeout(() => setArmed(true), CONFIRM_ARM_DELAY_MS);
    return () => clearTimeout(timer);
  }, [selectedOption]);

  // Close Step 2 confirmation cleanly if decision gets resolved externally.
  useEffect(() => {
    if (!decision.open) {
      setSelectedOption(null);
      setOpenedAt(null);
    }
  }, [decision.open]);

  if (!decision.open) {
    return (
      <div
        ref={containerRef}
        className="shrink-0 border-t border-border-default bg-surface-base px-4 py-3 md:px-6"
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-label text-tone-success-fg">
            <CheckCircle2 className="h-4 w-4" />
            <span>
              Resolved with{" "}
              <strong className="font-mono">{decision.resolved_option ?? "decision"}</strong>
            </span>
          </div>
          {decision.resolved_text ? (
            <p className="text-caption text-ink-muted truncate max-w-[36rem]">
              “{decision.resolved_text}”
            </p>
          ) : null}
        </div>
      </div>
    );
  }

  const reviewablePlaces = places.filter((p) => p.id !== "overview" && p.id !== "notes");
  const unopenedPlaces = reviewablePlaces.filter((p) => !openedPlaces.includes(p.id));
  const openMajorFindings = (decision.findings ?? []).filter(
    (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
  );
  const offeredEntries = decision.menu.filter((m) => m.offered);
  const withheldEntries = decision.menu.filter((m) => !m.offered);

  const primaryOption =
    offeredEntries.find((m) => m.recommended)?.option ?? offeredEntries[0]?.option;

  const isAdjustLike = Boolean(selectedEntry?.to_node);
  const unroutedNotes = (selectedEntry?.note_routing ?? []).filter(
    (r) => r.target_kind === "no_session",
  );
  const proofBlockedNotes = (selectedEntry?.note_routing ?? []).filter(
    (r) => r.builder_cannot_edit_proof,
  );
  const needsUnopenedAck = unopenedPlaces.length > 0 && !isAdjustLike;
  const blockedByQuestions = missingQuestions.length > 0;

  return (
    <div
      ref={containerRef}
      tabIndex={-1}
      className="shrink-0 border-t border-border-default bg-surface-base px-4 py-3 shadow-md md:px-6 focus:outline-none"
    >
      {resolveError ? (
        <div className="mb-3">
          <ErrorBanner error={resolveError} />
        </div>
      ) : null}

      {!selectedEntry ? (
        <div className="space-y-2.5">
          {!canResolve ? (
            <div className="flex items-center gap-2 text-caption text-tone-info-fg">
              <Lock className="h-3.5 w-3.5" />
              <span>Read-only session — approver role required to sign this decision.</span>
            </div>
          ) : null}

          <div className="flex flex-wrap items-center justify-between gap-2.5">
            <div className="flex flex-wrap items-center gap-2">
              {offeredEntries.map((entry, idx) => {
                const isPrimary = entry.option === primaryOption;
                const consequenceBits: string[] = [];
                if (entry.to_node) {
                  consequenceBits.push(`→ ${entry.to_node}`);
                } else if (entry.next_nodes && entry.next_nodes.length > 0) {
                  consequenceBits.push(`→ ${entry.next_nodes.join(", ")}`);
                }
                if (entry.next_round && entry.max_rounds) {
                  consequenceBits.push(`round ${entry.next_round} of ${entry.max_rounds}`);
                }
                if (entry.note_routing && entry.note_routing.length > 0) {
                  consequenceBits.push(`${entry.note_routing.length} notes`);
                }
                return (
                  <Button
                    key={entry.option}
                    variant={isPrimary ? "primary" : "secondary"}
                    disabled={!canResolve}
                    onClick={() => {
                      setOpenedAt({ runRev: runRevision, notes: noteCount });
                      setSelectedOption(entry.option);
                    }}
                    className="h-auto py-1.5"
                  >
                    <span className="font-mono text-caption opacity-75">{idx + 1}</span>
                    <span>{entry.option}</span>
                    {entry.recommended ? (
                      <span className="rounded-full bg-surface-base/20 px-1.5 py-0.5 text-caption">
                        recommended
                      </span>
                    ) : null}
                    {consequenceBits.length > 0 ? (
                      <span className="hidden sm:inline text-caption opacity-85">
                        ({consequenceBits.join(" · ")})
                      </span>
                    ) : null}
                  </Button>
                );
              })}
            </div>

            {withheldEntries.length > 0 ? (
              <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
                {withheldEntries.map((entry) => (
                  <span key={entry.option}>
                    <span className="font-mono">{entry.option}</span> unavailable
                    {entry.not_offered_reason ? `: ${entry.not_offered_reason}` : ""}
                  </span>
                ))}
              </div>
            ) : null}
          </div>
        </div>
      ) : (
        <section
          ref={confirmPanelRef}
          tabIndex={-1}
          aria-label={`Confirm decision ${selectedEntry.option}`}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation();
              setSelectedOption(null);
              setOpenedAt(null);
            }
          }}
          className="max-h-[70dvh] overflow-y-auto space-y-3 rounded-md border border-tone-warning-border bg-tone-warning-bg/45 p-3.5 focus:outline-none"
        >
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div>
              <h2 className="text-title3 text-ink-primary">
                Confirm: <span className="font-mono">{selectedEntry.option}</span>
              </h2>
              <p className="text-caption text-ink-muted">
                {selectedEntry.to_node
                  ? `Routes back to ${selectedEntry.to_node}${selectedEntry.next_round && selectedEntry.max_rounds ? ` (round ${selectedEntry.next_round} of ${selectedEntry.max_rounds})` : ""}.`
                  : selectedEntry.next_nodes && selectedEntry.next_nodes.length > 0
                    ? `Advances to ${selectedEntry.next_nodes.join(", ")}${selectedEntry.next_task_count ? ` (${selectedEntry.next_task_count} tasks)` : ""}.`
                    : "Records your signed decision on this run."}
              </p>
            </div>
            <TonePill tone="warning">Step 2 of 2</TonePill>
          </div>

          {staleConfirm ? (
            <div
              role="alert"
              className="flex items-center gap-2 rounded-sm border border-tone-danger-border bg-tone-danger-bg px-3 py-2 text-label text-tone-danger-fg"
            >
              <AlertTriangle className="h-4 w-4 shrink-0" />
              <span>
                {runRevChanged && runRevision !== undefined
                  ? `This run updated to revision ${runRevision} while confirmation was open.`
                  : "Decision notes changed while confirmation was open."}{" "}
                Cancel and inspect the updated state before signing.
              </span>
            </div>
          ) : null}

          {blockedByQuestions ? (
            <div
              role="alert"
              className="flex flex-wrap items-center justify-between gap-2 rounded-sm border border-tone-danger-border bg-tone-danger-bg px-3 py-2 text-label text-tone-danger-fg"
            >
              <span>
                {missingQuestions.length} required{" "}
                {missingQuestions.length === 1 ? "question needs" : "questions need"} an answer
                before submitting.
              </span>
              <Button variant="secondary" size="sm" onClick={onJumpToQuestions}>
                Go to questions
              </Button>
            </div>
          ) : null}

          {/* Disclose accepted major/blocking findings & note destinations */}
          <div className="space-y-1.5 text-caption text-ink-body">
            {openMajorFindings.length > 0 && !isAdjustLike ? (
              <p className="text-tone-danger-fg">
                <strong>{openMajorFindings.length} open major/blocking findings</strong> will be
                accepted as-is on this option.
              </p>
            ) : null}

            {selectedEntry.note_routing && selectedEntry.note_routing.length > 0 ? (
              <div>
                <p className="font-medium text-ink-primary">
                  Carried notes ({selectedEntry.note_routing.length}):
                </p>
                <ul className="mt-1 space-y-0.5 pl-4 list-disc">
                  {selectedEntry.note_routing.map((dest) => (
                    <li
                      key={`${formatPartLabel(dest.part)}:${dest.passage?.start ?? 0}-${dest.passage?.end ?? 0}:${dest.target_kind}:${dest.target_name ?? ""}`}
                    >
                      <span className="font-mono">{formatPartLabel(dest.part)}</span>
                      {dest.passage ? ` ${formatPassage(dest.passage)}` : ""} →{" "}
                      <span className="font-medium">
                        {dest.target_kind === "no_session" ? "no active session" : dest.target_kind}
                        {dest.target_name ? ` (${dest.target_name})` : ""}
                      </span>
                      {dest.builder_cannot_edit_proof ? (
                        <span className="text-tone-warning-fg"> — builder cannot edit proof</span>
                      ) : null}
                    </li>
                  ))}
                </ul>
              </div>
            ) : null}

            {unroutedNotes.length > 0 ? (
              <p className="text-tone-warning-fg">
                {unroutedNotes.length} {unroutedNotes.length === 1 ? "note" : "notes"} will reach no
                active session under this option.
              </p>
            ) : null}

            {proofBlockedNotes.length > 0 ? (
              <p className="text-tone-warning-fg">
                Proof-file notes cannot be edited by implementation builders; choose an adjust route
                if proof tests must change.
              </p>
            ) : null}
          </div>

          {unopenedPlaces.length > 0 ? (
            <div className="rounded-sm border border-border-default bg-surface-base p-2.5 text-caption">
              <p className="font-medium text-ink-primary">
                You have not opened ({unopenedPlaces.length}):
              </p>
              <div className="mt-1.5 flex flex-wrap gap-1.5">
                {unopenedPlaces.map((p) => (
                  <button
                    key={p.id}
                    type="button"
                    onClick={() => {
                      setSelectedOption(null);
                      setOpenedAt(null);
                      onJumpToPlace(p.id);
                    }}
                    className="rounded-xs border border-border-subtle bg-surface-subtle px-2 py-0.5 text-caption text-ink-body hover:bg-ctrl-highlight cursor-pointer"
                  >
                    {p.label}
                  </button>
                ))}
              </div>
              {needsUnopenedAck ? (
                <label className="mt-2 flex items-center gap-2 text-body text-ink-primary cursor-pointer">
                  <input
                    type="checkbox"
                    checked={ackUnopened}
                    onChange={(e) => setAckUnopened(e.target.checked)}
                    className="h-4 w-4 accent-ctrl-primary-bg"
                  />
                  <span>I understand unopened sections remain and want to sign anyway.</span>
                </label>
              ) : null}
            </div>
          ) : null}

          {/* Optional note/answer textarea (always starts empty, never copies carried notes into text) */}
          <div>
            <label
              htmlFor="decision-answer-text"
              className="block text-caption font-medium text-ink-primary"
            >
              {isAdjustLike
                ? "Additional guidance for the next round (optional)"
                : "Decision note (optional)"}
            </label>
            <textarea
              id="decision-answer-text"
              rows={2}
              value={answerText}
              onChange={(e) => onAnswerTextChange(e.target.value)}
              placeholder={
                isAdjustLike
                  ? "Carried notes above are sent automatically; add overall guidance here if needed…"
                  : "Optional summary recorded with your decision…"
              }
              className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
            />
          </div>

          <div className="flex flex-wrap items-center justify-end gap-2">
            <Button
              variant="secondary"
              size="sm"
              onClick={() => {
                setSelectedOption(null);
                setOpenedAt(null);
              }}
              disabled={resolving}
            >
              Back
            </Button>
            <Button
              variant="primary"
              size="sm"
              disabled={
                !armed ||
                resolving ||
                staleConfirm ||
                blockedByQuestions ||
                (needsUnopenedAck && !ackUnopened)
              }
              onClick={() =>
                onResolve(
                  selectedEntry.option,
                  answerText.trim().length > 0 ? answerText.trim() : null,
                )
              }
            >
              <Send className="h-3.5 w-3.5" />
              {resolving ? "Signing…" : `Sign ${selectedEntry.option}`}
            </Button>
          </div>
        </section>
      )}
    </div>
  );
}
