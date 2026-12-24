import { AlertTriangle, CheckCircle2, Lock, Send } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { OperationInputs, operationInputsSignature } from "../../components/OperationInputs";
import { ErrorBanner } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import {
  formatOptionLabel,
  formatPartLabel,
  formatPassage,
  formatRecordedOption,
} from "../../lib/format";
import { CONFIRM_ARM_DELAY_MS } from "../../lib/ui-helpers";
import type {
  DecisionMenuEntry,
  DecisionView,
  ModelPick,
  QuestionItem,
} from "../../protocol/generated";
import { continueEffect, recoveryEffect } from "../inbox/inbox";
import { ContinueWith, type NextPick } from "../models/ContinueWith";
import { type DecisionPlace, isReviewablePlace } from "./DecisionPlaces";

/** What a confirmation is armed against: the drift the decision shows and the option's entry. */
function offerOf(decision: DecisionView, option: string): string {
  const entry = decision.menu.find((m) => m.option === option);
  // A new note changes its destinations. Keep that confirmation visible and block signing below.
  return JSON.stringify([
    decision.config_drift ?? null,
    entry ? { ...entry, note_routing: undefined } : null,
  ]);
}

export function DecisionBar({
  decision,
  actorKey,
  runRevision,
  stopped = false,
  signingIssue,
  noteCount,
  unsentCount = 0,
  places,
  openedPlaces,
  missingQuestions,
  answerText,
  canResolve,
  resolving,
  resolveError,
  otherDecisions = 0,
  onAnswerTextChange,
  onJumpToQuestions,
  onJumpToPlace,
  onResolve,
  onReadAgain,
  onConfirmOpenChange,
  containerRef,
}: {
  decision: DecisionView;
  actorKey?: string | undefined;
  runRevision: number | undefined;
  stopped?: boolean;
  signingIssue?: string | undefined;
  noteCount: number;
  unsentCount?: number;
  places: readonly DecisionPlace[];
  openedPlaces: readonly string[];
  missingQuestions: readonly QuestionItem[];
  answerText: string;
  canResolve: boolean;
  resolving: boolean;
  resolveError: unknown;
  otherDecisions?: number;
  onAnswerTextChange: (text: string) => void;
  onJumpToQuestions: () => void;
  onJumpToPlace: (placeId: string) => void;
  /** `model` is the one a retry goes on with, when the person picked it. */
  onResolve: (option: string, text: string | null, model?: ModelPick) => void;
  /** Reads the decision again from the daemon and answers the fresh view, or none when the read fails. */
  onReadAgain: () => Promise<DecisionView | undefined>;
  onConfirmOpenChange?: (open: boolean) => void;
  containerRef: React.RefObject<HTMLDivElement | null>;
}) {
  const [selectedOption, setSelectedOption] = useState<string | null>(null);
  const inputsSig = operationInputsSignature(decision.operation_inputs);
  // The model a retry goes on with, as it was when its confirmation opened.
  const [goingOnWith, setGoingOnWith] = useState<NextPick | null>(null);
  const [openedAt, setOpenedAt] = useState<{
    runRev: number | undefined;
    notes: number;
    routing: string;
    inputsSig: string;
  } | null>(null);
  // The offer the open confirmation was armed against, taken from the first view that offers the
  // option: a withheld option asked for again opens before the fresh view reaches this bar.
  const [armedOffer, setArmedOffer] = useState<string | null>(null);
  // A grant's field belongs to its confirmation, so the proposal never reaches the note draft the
  // other options start from.
  const [grantAmount, setGrantAmount] = useState("");
  const [armed, setArmed] = useState(false);
  const [ackUnopened, setAckUnopened] = useState(false);
  const confirmPanelRef = useRef<HTMLDivElement>(null);

  // Reset confirmation state whenever the decision identity or authenticated daemon/actor changes.
  // biome-ignore lint/correctness/useExhaustiveDependencies: intentional reset when navigating between decisions or switching actor/daemon
  useEffect(() => {
    setSelectedOption(null);
    setOpenedAt(null);
    setArmedOffer(null);
    setArmed(false);
    setAckUnopened(false);
    onConfirmOpenChange?.(false);
  }, [decision.id, decision.run, actorKey]);

  const selectedEntry: DecisionMenuEntry | undefined = decision.menu.find(
    (m) => m.option === selectedOption,
  );
  const offer = selectedOption === null ? null : offerOf(decision, selectedOption);
  if (offer !== null && armedOffer === null && selectedEntry?.offered) {
    setArmedOffer(offer);
  }
  // A read that changes the drift or the option's entry closes the confirmation, so the person
  // chooses again from what the page now shows.
  if (offer !== null && armedOffer !== null && offer !== armedOffer) {
    setSelectedOption(null);
    setOpenedAt(null);
    setArmedOffer(null);
  }
  const confirmOpen = Boolean(decision.open && canResolve && selectedEntry);

  const openConfirmFor = (entry: DecisionMenuEntry, next: NextPick | null = null) => {
    setGoingOnWith(next);
    setOpenedAt({
      runRev: runRevision,
      notes: noteCount,
      inputsSig,
      routing: JSON.stringify(entry.note_routing ?? []),
    });
    setSelectedOption(entry.option);
    setArmedOffer(null);
    setGrantAmount(entry.grant?.amount ?? "");
    onConfirmOpenChange?.(true);
  };

  // What withholds an option can change while the decision waits (a person edits the
  // configuration `rebind` applies), so asking for one reads the decision once and opens the
  // confirmation when the fresh view offers it.
  const askWithheld = (option: string) => {
    if (!canResolve) {
      return;
    }
    const asked = decision.id;
    void onReadAgain().then((fresh) => {
      const entry = fresh?.menu.find((m) => m.option === option);
      if (fresh?.id === asked && fresh.open && entry?.offered) {
        openConfirmFor(entry);
      }
    });
  };

  const closeConfirm = () => {
    setSelectedOption(null);
    setOpenedAt(null);
    setArmedOffer(null);
    onConfirmOpenChange?.(false);
  };

  useEffect(() => {
    onConfirmOpenChange?.(confirmOpen);
    return () => onConfirmOpenChange?.(false);
  }, [confirmOpen, onConfirmOpenChange]);
  const runRevChanged =
    openedAt !== null &&
    runRevision !== undefined &&
    openedAt.runRev !== undefined &&
    runRevision !== openedAt.runRev;
  const notesChanged =
    openedAt !== null &&
    (noteCount !== openedAt.notes ||
      JSON.stringify(selectedEntry?.note_routing ?? []) !== openedAt.routing);
  const inputsChanged = openedAt !== null && inputsSig !== openedAt.inputsSig;
  const staleConfirm = selectedOption !== null && (runRevChanged || notesChanged || inputsChanged);

  // Enforce >= 400 ms arm lock and move keyboard focus when Step 2 opens.
  // Deliberately omit `runRevision`, `noteCount`, and `inputsSig` from dependencies so live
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

  // Close Step 2 confirmation cleanly if decision gets resolved externally or approver access drops.
  useEffect(() => {
    if (!decision.open || !canResolve) {
      setSelectedOption(null);
      setOpenedAt(null);
      setArmedOffer(null);
    }
  }, [decision.open, canResolve]);

  if (!decision.open) {
    return (
      <div
        ref={containerRef}
        className="shrink-0 border-t border-border-default bg-surface-base px-4 py-3 md:px-6"
      >
        {resolveError ? (
          <div role="alert" className="mb-2">
            <p>This decision is closed. Check the recorded option and run status.</p>
            <ErrorBanner error={resolveError} />
          </div>
        ) : null}
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-label text-tone-success-fg">
            <CheckCircle2 className="h-4 w-4" />
            <span>
              {decision.resolved_option ? (
                <>
                  Resolved with{" "}
                  <strong>{formatRecordedOption(decision.menu, decision.resolved_option)}</strong>
                </>
              ) : (
                "Closed without a decision"
              )}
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

  const reviewablePlaces = places.filter(isReviewablePlace);
  const unopenedPlaces = reviewablePlaces.filter((p) => !openedPlaces.includes(p.id));
  const openMajorFindings = (decision.findings ?? []).filter(
    (f) => !f.settled && (f.severity === "major" || f.severity === "blocking"),
  );
  const offeredEntries = decision.menu.filter((m) => m.offered);
  const withheldEntries = decision.menu.filter((m) => !m.offered);

  // A failed session goes on with another model through its retry, which every way on is.
  const retryEntry =
    decision.stopped_on && canResolve ? offeredEntries.find((m) => m.option === "retry") : null;
  const primaryOption = retryEntry
    ? null
    : (offeredEntries.find((m) => m.recommended)?.option ?? offeredEntries[0]?.option);
  const signs = goingOnWith ? "Continue" : selectedEntry ? formatOptionLabel(selectedEntry) : "";
  const confirms = goingOnWith ? `Continue with ${goingOnWith.words}` : signs;

  const isAdjustLike = Boolean(selectedEntry?.to_node);
  const granting = decision.kind === "cap" && selectedOption === "grant";
  const fieldText = granting ? grantAmount : answerText;
  const signedText = fieldText.trim().length > 0 ? fieldText.trim() : null;
  const unroutedNotes = (selectedEntry?.note_routing ?? []).filter(
    (r) => r.target_kind === "no_session",
  );
  const proofBlockedNotes = (selectedEntry?.note_routing ?? []).filter(
    (r) => r.builder_cannot_edit_proof,
  );
  const needsUnopenedAck = unopenedPlaces.length > 0 && !isAdjustLike;
  const blockedByQuestions = missingQuestions.length > 0;
  const canPreview = canResolve && runRevision !== undefined && !signingIssue;
  const canSign =
    canPreview &&
    selectedEntry?.offered &&
    armed &&
    !resolving &&
    !staleConfirm &&
    !blockedByQuestions &&
    (!needsUnopenedAck || ackUnopened);

  const sign = (option: string) =>
    goingOnWith?.pick
      ? onResolve(option, signedText, goingOnWith.pick)
      : onResolve(option, signedText);

  return (
    <div
      ref={containerRef}
      tabIndex={-1}
      className={`min-h-0 overflow-y-auto border-t border-border-default focus:outline-none ${
        confirmOpen ? "bg-surface-raised" : "bg-surface-base px-4 py-3 md:px-6"
      }`}
    >
      {signingIssue && canResolve ? (
        <p role="status" className="px-4 py-2 text-label text-tone-warning-fg">
          {signingIssue}
        </p>
      ) : null}
      {resolveError && !confirmOpen ? (
        <div className="mb-3">
          <ErrorBanner error={resolveError} />
        </div>
      ) : null}

      {!confirmOpen || !selectedEntry ? (
        <div className="space-y-2.5">
          {!canResolve ? (
            <div className="flex items-center gap-2 text-caption text-tone-info-fg">
              <Lock className="h-3.5 w-3.5" />
              <span>Read-only review. An eligible project approver must sign this decision.</span>
            </div>
          ) : runRevision === undefined && !signingIssue ? (
            <div className="flex items-center gap-2 text-caption text-ink-muted">
              <span>Loading run revision before signing is enabled…</span>
            </div>
          ) : null}

          <div className="flex flex-col gap-3">
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-caption text-ink-muted tabular-nums min-w-0">
              <span className="whitespace-nowrap">
                {reviewablePlaces.length - unopenedPlaces.length}/{reviewablePlaces.length} places
              </span>
              <span aria-hidden="true">·</span>
              <span className="whitespace-nowrap">
                {noteCount} {noteCount === 1 ? "note" : "notes"}
              </span>
              {unopenedPlaces[0] ? (
                <>
                  <span aria-hidden="true">·</span>
                  <button
                    type="button"
                    onClick={() => {
                      const first = unopenedPlaces[0];
                      if (first) onJumpToPlace(first.id);
                    }}
                    className="truncate max-w-[14rem] text-tone-warning-fg hover:underline cursor-pointer"
                  >
                    Unopened: {unopenedPlaces[0].label}
                    {unopenedPlaces.length > 1 ? ` (+${unopenedPlaces.length - 1})` : ""}
                  </button>
                </>
              ) : null}
              {missingQuestions.length > 0 ? (
                <>
                  <span aria-hidden="true">·</span>
                  <button
                    type="button"
                    onClick={onJumpToQuestions}
                    className="whitespace-nowrap text-tone-warning-fg hover:underline cursor-pointer"
                  >
                    {missingQuestions.length} required{" "}
                    {missingQuestions.length === 1 ? "question" : "questions"}
                  </button>
                </>
              ) : null}
            </div>

            <div className="flex flex-wrap items-center gap-2">
              {offeredEntries.map((entry, idx) => {
                const isPrimary = entry.option === primaryOption;
                const displayLabel = formatOptionLabel(entry);
                const consequenceBits: string[] = [];
                if (decision.kind === "failure" && entry.option === "retry") {
                  consequenceBits.push(stopped ? "resume required" : "same commit");
                } else if (decision.kind === "failure" && entry.option === "stop") {
                  consequenceBits.push("keep history");
                } else if (entry.to_node) {
                  consequenceBits.push(`→ ${entry.to_node}`);
                } else if (entry.next_nodes && entry.next_nodes.length > 0) {
                  consequenceBits.push(`→ ${entry.next_nodes.join(", ")}`);
                }
                if (entry.next_round && entry.max_rounds) {
                  consequenceBits.push(`round ${entry.next_round} of ${entry.max_rounds}`);
                }
                if (entry.note_routing && entry.note_routing.length > 0) {
                  const forwarded = entry.note_routing.filter(
                    (r) => r.target_kind !== "no_session" && r.target_kind !== "none",
                  ).length;
                  consequenceBits.push(`${noteCount} saved · ${forwarded} forwarded`);
                }
                return (
                  <Button
                    key={entry.option}
                    variant={isPrimary ? "primary" : "secondary"}
                    disabled={!canPreview}
                    onClick={() => openConfirmFor(entry)}
                    className="h-auto min-h-10 py-1.5 flex-1 flex-wrap whitespace-normal [overflow-wrap:anywhere]"
                  >
                    <span className="font-mono text-caption opacity-75">{idx + 1}</span>
                    <span>
                      <span>{displayLabel}</span>
                      <span aria-hidden="true">…</span>
                    </span>
                    {entry.recommended ? (
                      <span className="rounded-full bg-surface-base/20 px-1.5 py-0.5 text-caption">
                        recommended
                      </span>
                    ) : null}
                    {consequenceBits.length > 0 ? (
                      <span className="text-caption opacity-85">
                        ({consequenceBits.join(" · ")})
                      </span>
                    ) : null}
                  </Button>
                );
              })}
            </div>

            {decision.stopped_on && retryEntry ? (
              <ContinueWith
                stoppedOn={decision.stopped_on}
                disabled={!canPreview}
                verb="Continue…"
                onContinue={(next) => openConfirmFor(retryEntry, next)}
              />
            ) : null}

            {withheldEntries.length > 0 ? (
              <div className="flex flex-wrap items-center gap-2 text-caption text-ink-muted">
                {withheldEntries.map((entry) => (
                  <span key={entry.option}>
                    <button
                      type="button"
                      disabled={!canResolve || runRevision === undefined}
                      onClick={() => askWithheld(entry.option)}
                      className="underline decoration-dotted underline-offset-2 hover:text-ink-primary disabled:no-underline cursor-pointer disabled:cursor-default"
                    >
                      {formatOptionLabel(entry)}
                    </button>{" "}
                    unavailable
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
          aria-label={`Confirm decision: ${confirms}`}
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation();
              closeConfirm();
            } else if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault();
              if (canSign) sign(selectedEntry.option);
            }
          }}
          className="max-lg:max-h-[70dvh] overflow-y-auto space-y-3 px-4 py-4 md:px-6 focus:outline-none"
        >
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div>
              <h2 className="text-title3 text-ink-primary">Confirm: {confirms}</h2>
              <p className="text-caption text-ink-muted">
                {decision.kind === "failure"
                  ? goingOnWith
                    ? continueEffect(
                        decision.stopped_on?.step ?? decision.node,
                        goingOnWith.words,
                        stopped,
                      )
                    : recoveryEffect(selectedEntry.option, stopped)
                  : otherDecisions > 0
                    ? `This records your answer. The run still needs ${otherDecisions} more ${otherDecisions === 1 ? "decision" : "decisions"}.`
                    : decision.kind === "scope" || decision.kind === "contest"
                      ? "The agent receives your answer when the task resumes."
                      : selectedEntry.to_node
                        ? `Routes back to ${selectedEntry.to_node}${selectedEntry.next_round && selectedEntry.max_rounds ? ` (round ${selectedEntry.next_round} of ${selectedEntry.max_rounds})` : ""}.`
                        : selectedEntry.next_nodes && selectedEntry.next_nodes.length > 0
                          ? `Advances to ${selectedEntry.next_nodes.join(", ")}${selectedEntry.next_task_count ? ` (${selectedEntry.next_task_count} tasks)` : ""}.`
                          : "Records your signed decision on this run."}
              </p>
            </div>
            <TonePill tone="neutral">Step 2 of 2</TonePill>
          </div>
          {unsentCount > 0 ? (
            <p role="status" className="text-label text-tone-warning-fg">
              {unsentCount === 1 ? "One private note stays" : `${unsentCount} private notes stay`}{" "}
              in this tab. Signing sends only your decision and answers. Choose Back to share a note
              first.
            </p>
          ) : null}

          {decision.kind === "scope" || decision.kind === "contest" ? (
            <p className="whitespace-pre-wrap break-words text-body text-ink-primary">
              {decision.question}
            </p>
          ) : null}
          <OperationInputs
            inputs={decision.operation_inputs}
            description="Untrusted values submitted for this operation. Verify before signing."
            compact
          />
          {staleConfirm ? (
            <div
              role="alert"
              className="flex items-center gap-2 rounded-sm border border-tone-danger-border bg-tone-danger-bg px-3 py-2 text-label text-tone-danger-fg"
            >
              <AlertTriangle className="h-4 w-4 shrink-0" />
              <span>
                {runRevChanged && runRevision !== undefined
                  ? `This run updated to revision ${runRevision} while confirmation was open.`
                  : inputsChanged
                    ? "Submitted operation inputs changed while confirmation was open."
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
                  Note destinations ({selectedEntry.note_routing.length})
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

          {/* The note, guidance or grant amount: it never copies carried notes, and a grant's starts with the proposal. */}
          <div>
            <label
              htmlFor="decision-answer-text"
              className="block text-caption font-medium text-ink-primary"
            >
              {granting
                ? formatOptionLabel(selectedEntry)
                : isAdjustLike
                  ? "Additional guidance for the next round (optional)"
                  : "Decision note (optional)"}
            </label>
            <textarea
              id="decision-answer-text"
              rows={2}
              value={fieldText}
              onChange={(e) => (granting ? setGrantAmount : onAnswerTextChange)(e.target.value)}
              placeholder={
                granting
                  ? (selectedEntry.grant?.amount ?? "")
                  : isAdjustLike
                    ? "Carried notes above are sent automatically; add overall guidance here if needed…"
                    : "Optional summary recorded with your decision…"
              }
              className="mt-1 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary placeholder:text-ink-muted focus:border-border-focus focus:outline-none"
            />
            {resolveError ? (
              <div className="mt-2">
                <ErrorBanner error={resolveError} />
              </div>
            ) : null}
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-caption text-ink-muted">
              {!armed
                ? "Arming confirmation…"
                : staleConfirm
                  ? "Review updated state before signing"
                  : "Press ⌘Enter / Ctrl+Enter to sign"}
            </span>
            <div className="flex flex-nowrap items-center gap-2">
              <Button variant="secondary" size="sm" onClick={closeConfirm} disabled={resolving}>
                Back
              </Button>
              <Button
                variant="primary"
                size="sm"
                disabled={!canSign}
                onClick={() => sign(selectedEntry.option)}
              >
                <Send className="h-3.5 w-3.5" />
                {resolving ? "Signing…" : `Sign ${signs}`}
              </Button>
            </div>
          </div>
        </section>
      )}
    </div>
  );
}
