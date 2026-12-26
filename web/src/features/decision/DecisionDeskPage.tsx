import { Link, useNavigate } from "@tanstack/react-router";
import {
  ArrowLeft,
  Check,
  Copy,
  Diamond,
  Flag,
  Network,
  PanelLeftClose,
  PanelLeftOpen,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { CodeDiffViewer } from "../../components/CodeDiffViewer";
import { RunStages } from "../../components/RunStages";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, EvidenceDrawer, TonePill } from "../../components/ui";
import { Words } from "../../components/Words";
import { splitNumberedLines } from "../../lib/diff";
import { decisionDraftStore, useDecisionDraft } from "../../lib/drafts";
import {
  formatAppliedRunner,
  formatLinesParam,
  formatRecordedOption,
  parseLinesParam,
  partKey,
  shortRunId,
} from "../../lib/format";
import { isTypingOrDialogOpen } from "../../lib/ui-helpers";
import { hasMinimumRole, YuntaRpcError } from "../../protocol/client";
import type { NoteView, Part, Passage } from "../../protocol/generated";
import {
  useDecision,
  useDecisionMutations,
  useMaintenanceState,
  useOpenedPlaces,
  useOptionalRealtimeConnectionState,
  useRecordOpenedPlace,
  useRun,
  useRunEvents,
  useRunTopicSubscription,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { failureDetail, failureWords, recoveryEffect } from "../inbox/inbox";
import { modelWords } from "../models/model";
import { DecisionBar } from "./DecisionBar";
import {
  buildDecisionPlaces,
  buildSubmitAnswers,
  isReviewablePlace,
  missingRequiredQuestions,
  notesForPart,
  placeIdForPart,
  taskBudgetRisk,
} from "./DecisionPlaces";
import {
  ChangedFilePlace,
  ChoicesPlace,
  FindingsPlace,
  NotesPlace,
  OverviewPlace,
  QuestionsPlace,
  SimpleListPlace,
  TaskPlace,
} from "./DecisionPlaceViews";
import { PlaceRailList } from "./PlaceRailList";

export interface DecisionSearchParams {
  place?: string;
  lines?: string;
}

const PERMANENT_OPENED_PLACE_ERRORS = new Set([
  "invalid",
  "forbidden",
  "not_found",
  "refused",
  "conflict",
  "unauthenticated",
  "unauthorized",
  "feature_disabled",
]);
/** Bounds transient `decision.mark_opened` retry attempts per place to three exponential-backoff tries (2s, 4s, 8s). */
const MAX_OPENED_PLACE_RETRIES = 3;
/** Base delay in milliseconds for transient `decision.mark_opened` backoff before doubling per retry attempt. */
const OPENED_PLACE_RETRY_BASE_MS = 2_000;

function isTransientOpenedPlaceError(err: unknown): boolean {
  if (err instanceof YuntaRpcError) {
    return !PERMANENT_OPENED_PLACE_ERRORS.has(err.code);
  }
  return true;
}

function isProofPart(part: Part): boolean {
  if (part.kind === "proof" || part.kind === "proof_file") {
    return true;
  }
  if (part.kind === "qualified_shown") {
    return isProofPart(part.inner);
  }
  return false;
}

export function DecisionDeskPage({
  runId,
  decisionId,
  search,
}: {
  runId: string;
  decisionId: string;
  search: DecisionSearchParams;
}) {
  const navigate = useNavigate();
  const connectionState = useOptionalRealtimeConnectionState();
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const runQuery = useRun(runId, workspaceReady);
  const decisionQuery = useDecision({ run_id: runId, decision_id: decisionId }, workspaceReady);
  const mutations = useDecisionMutations();

  useRunTopicSubscription(workspaceReady ? runId : undefined, false, runQuery.data?.revision);

  const actorId = initQuery.data?.actor_id;
  const access = useWorkspaceAccess(workspaceReady, { run: runQuery.data });
  const canApprove =
    !!runQuery.data &&
    access.canApproveActiveProject &&
    hasMinimumRole(initQuery.data?.role, "approver") &&
    runQuery.data?.decisions.find((item) => item.id === decisionId)?.can_resolve !== false;
  const signingIssue =
    connectionState !== "connected"
      ? "Signing is paused until you reconnect. Your draft stays in this tab."
      : runQuery.isError || decisionQuery.isError
        ? "Signing is paused. Reload the run to check the current decision."
        : undefined;
  const draft = useDecisionDraft(actorId, runId, decisionId);
  const decision = decisionQuery.data;
  const run = runQuery.data;
  const intervention = decision?.kind === "scope" || decision?.kind === "contest";
  const history = useRunEvents(
    runId,
    workspaceReady && intervention && Boolean(decision?.open && decision.plan && run?.usage.cap),
  );
  const openedPlacesQuery = useOpenedPlaces(
    decisionId,
    workspaceReady && Boolean(decision?.id && actorId),
  );
  const recordOpenedPlace = useRecordOpenedPlace();
  const places = useMemo(() => (decision ? buildDecisionPlaces(decision) : []), [decision]);

  const mergedOpenedPlaces = useMemo(() => {
    const serverPlaces = openedPlacesQuery.data ?? [];
    if (serverPlaces.length === 0) {
      return draft.state.openedPlaces;
    }
    const merged = new Set(draft.state.openedPlaces);
    for (const p of serverPlaces) {
      merged.add(p);
    }
    return Array.from(merged);
  }, [draft.state.openedPlaces, openedPlacesQuery.data]);

  const activePlaceId = useMemo(() => {
    if (search.place && places.some((p) => p.id === search.place)) {
      return search.place;
    }
    if (decision?.kind === "questions" && places.some((p) => p.id === "questions")) {
      return "questions";
    }
    return places[0]?.id ?? "overview";
  }, [search.place, places, decision?.kind]);

  const [railCollapsed, setRailCollapsed] = useState(true);
  const [mobileShowPlaces, setMobileShowPlaces] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [showProof, setShowProof] = useState(false);
  const resetResolve = mutations.resolveDecision.reset;
  const handleConfirmOpenChange = useCallback(
    (open: boolean) => {
      setConfirmOpen(open);
      if (open) {
        // A refusal belongs to the confirmation it answered, never to the next one opened.
        resetResolve();
      }
    },
    [resetResolve],
  );
  const [selectedBlockKey, setSelectedBlockKey] = useState<string | null>(null);
  const [selectedRange, setSelectedRange] = useState<Passage | null>(() =>
    parseLinesParam(search.lines),
  );
  const [drawerProof, setDrawerProof] = useState<{
    path: string;
    content: string;
    taskId: string;
  } | null>(null);
  const [copiedLink, setCopiedLink] = useState(false);

  const cardScrollRef = useRef<HTMLDivElement>(null);
  const decisionBarRef = useRef<HTMLDivElement>(null);

  // Unconditionally sync ?lines= on URL changes (including browser back/forward).
  useEffect(() => {
    setSelectedRange(parseLinesParam(search.lines));
  }, [search.lines]);

  const restoredKey = useRef("");
  const saved = draft.state.anchor;
  const unsent = Object.entries(draft.state.noteDrafts);
  useEffect(() => {
    if (!decision?.open || !actorId || restoredKey.current === draft.key) return;
    restoredKey.current = draft.key;
    if (
      !saved ||
      saved.place !== activePlaceId ||
      !draft.state.noteDrafts[saved.part] ||
      (search.lines && search.lines !== saved.lines)
    )
      return;
    setSelectedBlockKey(saved.part);
    setSelectedRange(parseLinesParam(saved.lines));
  }, [
    actorId,
    activePlaceId,
    decision?.open,
    draft.key,
    draft.state.noteDrafts,
    saved,
    search.lines,
  ]);

  const focused = useRef("");
  useLayoutEffect(() => {
    if (confirmOpen) {
      focused.current = "";
      return;
    }
    if (
      !saved ||
      !canApprove ||
      focused.current === draft.key ||
      !decision?.open ||
      !saved.selection ||
      !selectedRange ||
      activePlaceId !== saved.place
    )
      return;
    const field = cardScrollRef.current?.querySelector<HTMLInputElement>("[data-note-part]");
    if (!field || field.dataset.notePart !== saved.part) return;
    focused.current = draft.key;
    const { start, end, direction } = saved.selection;
    field.focus({ preventScroll: true });
    field.setSelectionRange(start, end, direction);
  }, [activePlaceId, canApprove, decision?.open, draft.key, confirmOpen, saved, selectedRange]);

  // Reset reading scroll whenever the active place changes unless an explicit line range is targeted.
  const hasExplicitRangeRef = useRef(Boolean(search.lines));
  hasExplicitRangeRef.current = Boolean(search.lines) || selectedRange !== null;
  // biome-ignore lint/correctness/useExhaustiveDependencies: intentional scroll reset on place transition
  useEffect(() => {
    if (cardScrollRef.current && !hasExplicitRangeRef.current) {
      cardScrollRef.current.scrollTop = 0;
    }
  }, [activePlaceId]);

  // Mark active place opened in persistent actor draft state and synchronize all
  // actor-scoped opened places via `decision.mark_opened` JSON-RPC, retrying after
  // transient failures or WebSocket reconnects.
  const decisionIdLoaded = decision?.id;
  const markPlaceOpened = draft.markPlaceOpened;
  const lastDecisionIdRef = useRef<string | undefined>(undefined);
  const visitedReviewableRef = useRef<Set<string>>(new Set());
  const syncedPlacesRef = useRef<Set<string>>(new Set());
  const terminalFailedPlacesRef = useRef<Set<string>>(new Set());
  const placeRetriesRef = useRef<
    Map<string, { retriesFailed: number; nextRetryAt: number | null }>
  >(new Map());
  const retryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const retryTimerDeadlineRef = useRef<number | null>(null);
  const [openedSyncNonce, setOpenedSyncNonce] = useState(0);
  const prevConnRef = useRef(connectionState);
  useEffect(() => {
    const prev = prevConnRef.current;
    prevConnRef.current = connectionState;
    if (prev !== "connected" && connectionState === "connected") {
      placeRetriesRef.current.clear();
      if (retryTimerRef.current !== null) {
        clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
        retryTimerDeadlineRef.current = null;
      }
      setOpenedSyncNonce((n) => n + 1);
    }
  }, [connectionState]);
  useEffect(() => {
    return () => {
      if (retryTimerRef.current !== null) {
        clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
        retryTimerDeadlineRef.current = null;
      }
    };
  }, []);
  const recordOpenedPlaceMutateAsync = recordOpenedPlace.mutateAsync;
  const openedPlacesFetched = openedPlacesQuery.isFetched;
  const draftOpenedPlaces = draft.state.openedPlaces;
  // biome-ignore lint/correctness/useExhaustiveDependencies: openedSyncNonce intentionally triggers retry reconciliation
  useEffect(() => {
    if (lastDecisionIdRef.current !== decisionIdLoaded) {
      lastDecisionIdRef.current = decisionIdLoaded;
      visitedReviewableRef.current.clear();
      syncedPlacesRef.current.clear();
      terminalFailedPlacesRef.current.clear();
      placeRetriesRef.current.clear();
    }
    if (!activePlaceId || !decisionIdLoaded || !actorId) {
      return;
    }
    markPlaceOpened(activePlaceId);
    if (isReviewablePlace({ id: activePlaceId })) {
      visitedReviewableRef.current.add(activePlaceId);
    }
    if (!openedPlacesFetched) {
      return;
    }
    const pendingPlaces = new Set<string>(visitedReviewableRef.current);
    for (const draftPlace of draftOpenedPlaces) {
      if (isReviewablePlace({ id: draftPlace })) {
        pendingPlaces.add(draftPlace);
      }
    }
    const scheduleTimerAt = (targetMs: number) => {
      // Never push back an existing earlier deadline when another place schedules a longer backoff.
      if (
        retryTimerRef.current !== null &&
        retryTimerDeadlineRef.current !== null &&
        retryTimerDeadlineRef.current <= targetMs
      ) {
        return;
      }
      if (retryTimerRef.current !== null) {
        clearTimeout(retryTimerRef.current);
      }
      retryTimerDeadlineRef.current = targetMs;
      const delayMs = Math.max(50, targetMs - Date.now());
      retryTimerRef.current = setTimeout(() => {
        retryTimerRef.current = null;
        retryTimerDeadlineRef.current = null;
        setOpenedSyncNonce((n) => n + 1);
      }, delayMs);
    };
    const scheduleTransientRetry = (syncKey: string) => {
      const priorFailures = placeRetriesRef.current.get(syncKey)?.retriesFailed ?? 0;
      if (priorFailures >= MAX_OPENED_PLACE_RETRIES) {
        // Exhausted all 3 retries (2s, 4s, 8s); wait for WebSocket reconnect to reset backoff.
        placeRetriesRef.current.set(syncKey, {
          retriesFailed: priorFailures + 1,
          nextRetryAt: null,
        });
        return;
      }
      const nextRetryAt = Date.now() + OPENED_PLACE_RETRY_BASE_MS * 2 ** priorFailures;
      placeRetriesRef.current.set(syncKey, {
        retriesFailed: priorFailures + 1,
        nextRetryAt,
      });
      scheduleTimerAt(nextRetryAt);
    };
    let earliestPendingRetryAt: number | null = null;
    const now = Date.now();
    for (const place of pendingPlaces) {
      const syncKey = `${decisionIdLoaded}:${place}`;
      if (syncedPlacesRef.current.has(syncKey) || terminalFailedPlacesRef.current.has(syncKey)) {
        continue;
      }
      if (openedPlacesQuery.data?.includes(place)) {
        syncedPlacesRef.current.add(syncKey);
        placeRetriesRef.current.delete(syncKey);
        continue;
      }
      const retryState = placeRetriesRef.current.get(syncKey);
      if (retryState) {
        if (retryState.nextRetryAt === null) {
          continue;
        }
        if (now < retryState.nextRetryAt) {
          if (earliestPendingRetryAt === null || retryState.nextRetryAt < earliestPendingRetryAt) {
            earliestPendingRetryAt = retryState.nextRetryAt;
          }
          continue;
        }
      }
      syncedPlacesRef.current.add(syncKey);
      void recordOpenedPlaceMutateAsync({
        run_id: runId,
        decision_id: decisionIdLoaded,
        place,
      })
        .then((ack) => {
          if (ack.ok) {
            placeRetriesRef.current.delete(syncKey);
          } else {
            syncedPlacesRef.current.delete(syncKey);
            terminalFailedPlacesRef.current.add(syncKey);
          }
        })
        .catch((err: unknown) => {
          syncedPlacesRef.current.delete(syncKey);
          if (isTransientOpenedPlaceError(err)) {
            scheduleTransientRetry(syncKey);
          } else {
            terminalFailedPlacesRef.current.add(syncKey);
          }
        });
    }
    if (earliestPendingRetryAt !== null) {
      scheduleTimerAt(earliestPendingRetryAt);
    }
  }, [
    runId,
    activePlaceId,
    decisionIdLoaded,
    actorId,
    markPlaceOpened,
    draftOpenedPlaces,
    openedPlacesFetched,
    openedPlacesQuery.data,
    openedSyncNonce,
    recordOpenedPlaceMutateAsync,
  ]);

  const selectPlace = useCallback(
    (nextPlaceId: string, preserveLines?: Passage | null, targetBlockKey?: string | null) => {
      // Clear stale selection and orphaned inline composers; reset reading scroll unless jumping to lines.
      setSelectedBlockKey(targetBlockKey ?? null);
      setSelectedRange(preserveLines ?? null);
      setMobileShowPlaces(false);
      if (cardScrollRef.current && !preserveLines) {
        cardScrollRef.current.scrollTop = 0;
      }
      const nextLines = formatLinesParam(preserveLines);
      void navigate({
        to: "/runs/$runId/decisions/$decisionId",
        params: { runId, decisionId },
        search: nextLines ? { place: nextPlaceId, lines: nextLines } : { place: nextPlaceId },
        replace: true,
      });
    },
    [navigate, runId, decisionId],
  );

  // Keyboard walkthrough: [, j/k, n (next unopened), p (toggle proof), c (decision bar), Esc.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        event.defaultPrevented ||
        event
          .composedPath()
          .some((el) => el instanceof HTMLElement && el.getAttribute("role") === "dialog") ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        isTypingOrDialogOpen(event.target)
      ) {
        return;
      }
      if (event.key === "[") {
        event.preventDefault();
        setRailCollapsed((prev) => !prev);
      } else if (event.key === "j" && places.length > 0) {
        event.preventDefault();
        const idx = places.findIndex((p) => p.id === activePlaceId);
        const next = places[(idx + 1) % places.length];
        if (next) selectPlace(next.id);
      } else if (event.key === "k" && places.length > 0) {
        event.preventDefault();
        const idx = places.findIndex((p) => p.id === activePlaceId);
        const prev = places[(idx - 1 + places.length) % places.length];
        if (prev) selectPlace(prev.id);
      } else if (event.key === "n" && places.length > 0) {
        event.preventDefault();
        const nextUnopened = places.find(
          (p) =>
            isReviewablePlace(p) && p.id !== activePlaceId && !mergedOpenedPlaces.includes(p.id),
        );
        if (nextUnopened) selectPlace(nextUnopened.id);
      } else if (event.key === "p") {
        event.preventDefault();
        setShowProof((prev) => !prev);
      } else if (event.key === "c") {
        event.preventDefault();
        decisionBarRef.current?.focus();
      } else if (event.key === "Escape") {
        setSelectedBlockKey(null);
        setSelectedRange(null);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [activePlaceId, places, mergedOpenedPlaces, selectPlace]);

  if (maintenanceReason) {
    return (
      <main className="mx-auto w-full max-w-4xl px-4 py-8">
        <MaintenanceNotice reason={maintenanceReason} />
      </main>
    );
  }

  if (!workspaceReady || decisionQuery.isLoading) {
    return (
      <main className="mx-auto w-full max-w-4xl px-4 py-8">
        <LoadingSkeleton rows={4} label="Loading decision" />
      </main>
    );
  }

  // A failed read again (on focus, or after an answer) keeps the decision on screen with the error beside it.
  if (!decision) {
    return (
      <main className="mx-auto w-full max-w-4xl px-4 py-8">
        <ErrorBanner error={decisionQuery.error} onRetry={() => void decisionQuery.refetch()} />
      </main>
    );
  }

  // Only gate decisions accept inline `decision.note` attachments on the backend.
  const remaining = run?.decisions.filter((item) => item.open && item.id !== decision.id) ?? [];
  const nextDecision = remaining[0];
  const remainingTokens = run ? Math.max(0, run.usage.cap - run.usage.weighted_tokens) : 0;
  const risk =
    intervention && decision.open && decision.plan && history.data && run?.usage.cap
      ? taskBudgetRisk(
          history.data.items.map((event) => event.body),
          decision.node,
          decision.plan.tasks.length,
          remainingTokens,
        )
      : null;
  // What the engine applied when it recorded this page's answer: its rows, never the rows the
  // decision showed, because `rebind` applies the configuration as it stands when the answer lands.
  const answered =
    mutations.resolveDecision.variables?.decision_id === decision.id
      ? mutations.resolveDecision.data
      : undefined;
  const appliedLines = [
    ...(answered?.rebound ?? []).map(formatAppliedRunner),
    ...(answered?.granted ? [answered.granted] : []),
  ];
  const canComment = canApprove && decision.open && decision.kind === "gate";
  const questions = decision.questions?.questions ?? [];
  const missingReq = missingRequiredQuestions(questions, draft.state.questionAnswers);

  const recordSelection = (field: EventTarget) => {
    if (
      !(field instanceof HTMLInputElement) ||
      !saved ||
      field.dataset.notePart !== saved.part ||
      field.selectionStart == null ||
      field.selectionEnd == null
    )
      return;
    draft.rememberSelection({
      start: field.selectionStart,
      end: field.selectionEnd,
      direction: field.selectionDirection ?? "none",
    });
  };
  const editNote = (part: string, text: string) => {
    const lines = formatLinesParam(selectedRange);
    draft.setNoteDraft(
      part,
      text,
      lines && run ? { part, lines, place: activePlaceId, revision: run.revision } : undefined,
    );
  };
  const handleSubmitNote = (
    part: Part,
    passage: Passage | null,
    text: string,
    onSuccess?: () => void,
  ) => {
    const cKey = partKey(part);
    mutations.addNote.mutate(
      {
        run_id: runId,
        decision_id: decisionId,
        part,
        passage,
        text,
      },
      {
        onSuccess: () => {
          if (decisionDraftStore.get(draft.key).noteDrafts[cKey] !== draft.state.noteDrafts[cKey])
            return;
          draft.setNoteDraft(cKey, "");
          setSelectedBlockKey(null);
          setSelectedRange(null);
          onSuccess?.();
        },
      },
    );
  };

  const handleDeleteNote = (note: NoteView) => {
    mutations.addNote.mutate({
      run_id: runId,
      decision_id: decisionId,
      part: note.part,
      passage: note.passage ?? null,
      text: "",
    });
  };

  const handleCopyActiveLink = () => {
    const url = new URL(window.location.href);
    url.searchParams.set("place", activePlaceId);
    const linesStr = formatLinesParam(selectedRange);
    if (linesStr) {
      url.searchParams.set("lines", linesStr);
    } else {
      url.searchParams.delete("lines");
    }
    void navigator.clipboard?.writeText(url.toString());
    setCopiedLink(true);
    setTimeout(() => setCopiedLink(false), 1500);
  };

  const reviewablePlaceCount = places.filter(isReviewablePlace).length;
  const files = places.filter((p) => p.group === "files");
  const tasks = places.filter((p) => p.group === "tasks");
  const urgent = (decision.findings ?? []).filter(
    (f) => !f.settled && (f.severity === "blocking" || f.severity === "major"),
  );
  const activeFiles = activePlaceId.startsWith("file:");
  const activeTask = activePlaceId.startsWith("task:");
  const tabs = [
    {
      label: decision.plan ? "Plan" : "Overview",
      id: "overview",
      open: activePlaceId === "overview",
    },
    ...(files[0]
      ? [{ label: "Changes", id: files[0].id, open: activeFiles, count: files.length }]
      : []),
    ...(tasks[0]
      ? [{ label: "Proof", id: activeTask ? activePlaceId : tasks[0].id, open: activeTask }]
      : []),
    ...places
      .filter((place) => ["findings", "questions", "notes"].includes(place.id))
      .map((place) => ({
        label: place.id === "notes" ? "Notes" : place.label,
        id: place.id,
        open: activePlaceId === place.id,
        count: place.badge,
      })),
  ];
  const alternatives = activeFiles ? files : activeTask ? tasks : [];
  const title =
    run?.request?.trim() ||
    decision.plan?.summary ||
    decision.question.split("\n")[0] ||
    decision.node;

  const failed = failureWords(decision.question);

  return (
    <div className="flex h-[calc(100dvh-52px)] lg:h-[calc(100dvh-58px)] flex-col overflow-hidden bg-surface-base">
      {/* Top context strip */}
      <div className="shrink-0 border-b border-border-subtle bg-surface-base px-4 py-2 md:px-6 md:py-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2 min-w-0">
            <Link
              to="/runs/$runId"
              params={{ runId }}
              className="inline-flex items-center gap-1 text-caption text-ink-muted hover:text-ink-primary"
            >
              <ArrowLeft className="h-3.5 w-3.5" />
              <span className="font-mono">{shortRunId(runId)}</span>
            </Link>
            <span className="text-caption text-ink-muted">·</span>
            {run?.target?.workspace ? (
              <span className="break-all text-caption text-ink-muted">
                {run.target.workspace} / {run.target.project_id}
              </span>
            ) : null}
            <span className="text-label text-ink-primary truncate max-w-52">
              {run?.workflow ?? "workflow"}
            </span>
            <span className="text-caption text-ink-muted">·</span>
            <span className="font-mono text-caption text-ink-muted">{decision.node}</span>
            <TonePill tone={decision.open ? "warning" : "success"}>
              {decision.open ? (canApprove ? "Needs you" : "Waiting for an approver") : "Resolved"}
            </TonePill>
            {decision.previous_round ? <TonePill tone="info">Round 2+</TonePill> : null}
          </div>

          <div className="flex items-center gap-1.5">
            <span className="hidden md:inline-flex">
              <Button
                variant="ghost"
                size="sm"
                onClick={() => setRailCollapsed((prev) => !prev)}
                aria-label={railCollapsed ? "Show place index" : "Hide place index"}
              >
                {railCollapsed ? (
                  <PanelLeftOpen className="h-3.5 w-3.5" />
                ) : (
                  <PanelLeftClose className="h-3.5 w-3.5" />
                )}
                <span className="hidden lg:inline">Places</span>
              </Button>
            </span>
            <span className="inline-flex md:hidden">
              <Button
                variant="ghost"
                size="sm"
                onClick={() => setMobileShowPlaces((prev) => !prev)}
              >
                {mobileShowPlaces
                  ? "Detail"
                  : `‹ Places (${reviewablePlaceCount > 0 ? reviewablePlaceCount : places.length})`}
              </Button>
            </span>
            <Button variant="secondary" size="sm" onClick={handleCopyActiveLink}>
              {copiedLink ? (
                <Check className="h-3.5 w-3.5 text-tone-success-fg" />
              ) : (
                <Copy className="h-3.5 w-3.5" />
              )}
              <span>{copiedLink ? "Copied" : "Copy link"}</span>
            </Button>
          </div>
        </div>

        <h1
          className="mt-1 truncate text-title3 md:text-title1 text-ink-primary font-semibold"
          title={title}
        >
          {renderBacktickSpans(title)}
        </h1>
        {run && (
          <div className="mt-1 hidden md:flex items-center justify-between gap-4">
            <RunStages run={run} node={decision.node} />
            <Link
              to="/runs/$runId"
              params={{ runId }}
              search={{ tab: "map" }}
              className="ml-auto inline-flex shrink-0 items-center gap-2 py-1 text-caption text-ink-muted hover:text-tone-accent-fg"
            >
              <Network className="size-4" />
              Run map
            </Link>
          </div>
        )}
        {decision.kind === "failure" && run ? (
          <p className="mt-1 text-label text-tone-danger-fg">{failureDetail(run, decision.node)}</p>
        ) : null}
        {saved && decision.open && run && saved.revision !== run.revision ? (
          <p role="status" className="mt-1 text-label text-tone-warning-fg">
            Your private note is from revision {saved.revision}. Review revision {run.revision}{" "}
            before sharing it.
          </p>
        ) : null}
        {unsent.length > 0 && !decision.open ? (
          <details className="text-label">
            <summary className="cursor-pointer">Private notes · {unsent.length} unsent</summary>
            <ul className="max-h-36 overflow-y-auto divide-y divide-border-default">
              {unsent.map(([part, text]) => (
                <li className="py-2" key={part}>
                  <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{text}</p>
                  <Button size="sm" variant="ghost" onClick={() => draft.setNoteDraft(part, "")}>
                    Discard private note
                  </Button>
                </li>
              ))}
            </ul>
          </details>
        ) : null}
        {risk && (
          <p role="status" className="mt-1 text-caption text-tone-warning-fg">
            {remainingTokens.toLocaleString()} weighted tokens left. At the current average,
            unstarted tasks alone may use {risk.estimate.toLocaleString()}.
          </p>
        )}
        {!decision.open && decision.resolved_option && (
          <div role="status" className="mt-2 flex flex-wrap items-center gap-2 text-label">
            {appliedLines.length > 0 ? (
              appliedLines.map((line) => (
                <span key={line} className="whitespace-pre-wrap text-tone-success-fg">
                  {line}
                </span>
              ))
            ) : (
              <span className="text-tone-success-fg">
                Recorded {formatRecordedOption(decision.menu, decision.resolved_option)}
                {answered?.picked
                  ? ` with ${modelWords(answered.picked)}`
                  : ` for ${decision.kind} · ${decision.id.slice(-6)}`}
              </span>
            )}
            {answered?.warnings?.map((warning) => (
              <span key={warning} className="text-tone-warning-fg">
                <Words of={warning} />
              </span>
            ))}
            {decision.kind === "failure" &&
              decision.resolved_option === "retry" &&
              run?.status === "stopped" && (
                <span className="text-tone-warning-fg">
                  Retry recorded. Resume this run to start the next attempt.
                </span>
              )}
            {nextDecision ? (
              <Link
                to="/runs/$runId/decisions/$decisionId"
                params={{ runId, decisionId: nextDecision.id }}
                className="text-tone-accent-fg underline"
              >
                {remaining.length}{" "}
                {remaining.length === 1 ? "decision remains" : "decisions remain"}. Review{" "}
                {nextDecision.kind} for {nextDecision.node} →
              </Link>
            ) : run ? (
              <Link to="/runs/$runId" params={{ runId }} className="text-tone-accent-fg underline">
                View run · {run.status} →
              </Link>
            ) : null}
          </div>
        )}
      </div>
      <div className="flex flex-1 min-h-0 flex-col lg:flex-row">
        <div
          data-decision-reading="true"
          inert={confirmOpen}
          aria-hidden={confirmOpen || undefined}
          className={`relative flex flex-1 flex-col min-w-0 min-h-0 overflow-hidden transition-opacity duration-150 ${
            confirmOpen ? "opacity-40 pointer-events-none select-none" : ""
          }`}
        >
          <nav
            aria-label="Review sections"
            className="flex min-h-11 items-stretch gap-5 shrink-0 overflow-x-auto px-4 md:px-6 border-b border-border-subtle"
          >
            {tabs.map((tab) => (
              <button
                type="button"
                key={tab.id}
                aria-current={tab.open ? "page" : undefined}
                onClick={() => {
                  setShowProof(tab.label === "Proof");
                  if (tab.id !== activePlaceId || mobileShowPlaces) selectPlace(tab.id);
                }}
                className="cursor-pointer text-label inline-flex shrink-0 items-center gap-1.5 border-b-2 border-transparent text-ink-muted hover:text-tone-accent-fg aria-current:border-tone-accent-solid aria-current:text-tone-accent-fg aria-current:font-semibold"
              >
                {tab.label}
                {"count" in tab && tab.count && (
                  <span className="rounded-sm bg-surface-subtle px-1 text-[11px] text-ink-muted">
                    {tab.count}
                  </span>
                )}
              </button>
            ))}
          </nav>
          <div className="flex flex-1 min-h-0">
            {!railCollapsed ? (
              <aside
                aria-label="Decision places"
                className="hidden md:flex w-[224px] shrink-0 flex-col overflow-y-auto border-r border-border-subtle bg-surface-subtle p-2.5"
              >
                <PlaceRailList
                  places={places}
                  activePlaceId={activePlaceId}
                  openedPlaces={mergedOpenedPlaces}
                  onSelect={(id) => selectPlace(id)}
                />
              </aside>
            ) : null}

            {/* Mobile two-step Places list OR reading card (zero double-scroll!) */}
            {mobileShowPlaces ? (
              <aside
                aria-label="Decision places mobile"
                className="flex md:hidden flex-1 flex-col overflow-y-auto bg-surface-subtle p-3"
              >
                <PlaceRailList
                  places={places}
                  activePlaceId={activePlaceId}
                  openedPlaces={mergedOpenedPlaces}
                  onSelect={(id) => selectPlace(id)}
                />
              </aside>
            ) : (
              <main
                ref={cardScrollRef}
                onSelectCapture={(event) => recordSelection(event.target)}
                onBlurCapture={(event) => recordSelection(event.target)}
                className="min-w-0 flex-1 overflow-y-auto px-4 py-4 md:px-6 md:py-6"
              >
                <div className="mx-auto w-full max-w-[920px] space-y-5">
                  {alternatives.length > 1 && (
                    <label className="flex items-center gap-3 text-label text-ink-muted">
                      {activeFiles ? "File" : "Task"}
                      <select
                        aria-label={activeFiles ? "Changed file" : "Proof task"}
                        className="min-w-0 max-w-full rounded-sm border border-border-default bg-surface-base px-2 py-1.5 text-ink-primary"
                        value={activePlaceId}
                        onChange={(e) => selectPlace(e.target.value)}
                      >
                        {alternatives.map((place) => (
                          <option key={place.id} value={place.id}>
                            {place.label}
                          </option>
                        ))}
                      </select>
                    </label>
                  )}
                  {decisionQuery.isError ? (
                    <ErrorBanner
                      error={decisionQuery.error}
                      onRetry={() => void decisionQuery.refetch()}
                    />
                  ) : null}
                  {runQuery.isError ? (
                    <ErrorBanner error={runQuery.error} onRetry={() => void runQuery.refetch()} />
                  ) : null}
                  {mutations.addNote.isError ? (
                    <ErrorBanner error={mutations.addNote.error} />
                  ) : null}

                  {activePlaceId === "overview" && decision.kind === "failure" ? (
                    <section className="space-y-3 [overflow-wrap:anywhere]">
                      <h2 className="font-semibold text-title2">
                        {failed.heading === title ? `${decision.node} failed` : failed.heading}
                      </h2>
                      {failed.text === "" ? null : (
                        <p className="whitespace-pre-line text-body">{failed.text}</p>
                      )}
                      {run ? (
                        <>
                          <p className="text-label text-ink-muted">Commit {run.base_sha}</p>
                          <ol className="divide-y divide-border-subtle">
                            {run.failures
                              ?.filter((f) => f.node === decision.node)
                              .map((f) => (
                                <li className="py-2 text-body" key={`${f.visit}-${f.at}`}>
                                  Attempt {f.visit} · {f.kind.replaceAll("_", " ")}
                                  {f.exit_code != null ? ` · Exit ${f.exit_code}` : ""} ·{" "}
                                  {new Date(f.at).toLocaleString()}
                                </li>
                              ))}
                          </ol>
                          <p className="text-label text-ink-muted">
                            Raw output is not included in this review. Inspect {decision.node} in{" "}
                            {run.workflow} at the commit above.
                          </p>
                          <Link
                            className="inline-flex min-h-10 items-center text-tone-accent-fg underline"
                            to="/runs/$runId"
                            params={{ runId }}
                            search={{ tab: "events" }}
                          >
                            Inspect run events
                          </Link>
                          {decision.open ? (
                            <div className="space-y-2">
                              <h3 className="font-semibold">What happens next</h3>
                              {decision.menu
                                .filter((m) => m.offered)
                                .map((m) => (
                                  <p className="text-body" key={m.option}>
                                    <strong>{m.label ?? m.option}</strong> ·{" "}
                                    {recoveryEffect(m.option, run.status === "stopped")}
                                  </p>
                                ))}
                            </div>
                          ) : null}
                        </>
                      ) : null}
                    </section>
                  ) : null}
                  {activePlaceId === "overview" ? (
                    <OverviewPlace decision={decision} onJumpPlace={(id) => selectPlace(id)} />
                  ) : activePlaceId.startsWith("task:") ? (
                    <TaskPlace
                      decision={decision}
                      taskId={activePlaceId.slice(5)}
                      showProof={showProof}
                      onToggleProof={() => setShowProof((prev) => !prev)}
                      selectedBlockKey={selectedBlockKey}
                      selectedRange={confirmOpen ? null : selectedRange}
                      noteDrafts={draft.state.noteDrafts}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSelectBlockRange={(bKey, range) => {
                        setSelectedBlockKey(range ? bKey : null);
                        setSelectedRange(range);
                      }}
                      onDraftChange={editNote}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                      onOpenProofDrawer={(taskId, path, content) =>
                        setDrawerProof({ taskId, path, content })
                      }
                    />
                  ) : activePlaceId.startsWith("file:") ? (
                    <ChangedFilePlace
                      decision={decision}
                      path={activePlaceId.slice(5)}
                      selectedRange={confirmOpen ? null : selectedRange}
                      noteDrafts={draft.state.noteDrafts}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSelectRange={(range) => {
                        setSelectedBlockKey(
                          range ? `changed_file:${activePlaceId.slice(5)}` : null,
                        );
                        setSelectedRange(range);
                      }}
                      onDraftChange={editNote}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                    />
                  ) : activePlaceId === "choices" ? (
                    <ChoicesPlace
                      decision={decision}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                    />
                  ) : activePlaceId === "out_of_scope" ? (
                    <SimpleListPlace
                      title="Out of scope"
                      items={decision.plan?.out_of_scope ?? []}
                      part={{ kind: "out_of_scope" }}
                      notes={notesForPart(decision.notes ?? [], (p) => p.kind === "out_of_scope")}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                    />
                  ) : activePlaceId === "risks" ? (
                    <SimpleListPlace
                      title="Risks"
                      items={decision.plan?.risks ?? []}
                      part={{ kind: "risks" }}
                      notes={notesForPart(decision.notes ?? [], (p) => p.kind === "risks")}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                    />
                  ) : activePlaceId === "findings" ? (
                    <FindingsPlace
                      decision={decision}
                      canComment={canComment}
                      savingNote={mutations.addNote.isPending}
                      onSubmitNote={handleSubmitNote}
                      onDeleteNote={handleDeleteNote}
                    />
                  ) : activePlaceId === "questions" ? (
                    <QuestionsPlace
                      decision={decision}
                      answers={draft.state.questionAnswers}
                      canEdit={canApprove && decision.open}
                      onChangeAnswer={draft.setQuestionAnswer}
                    />
                  ) : activePlaceId === "notes" ? (
                    <NotesPlace
                      notes={decision.notes ?? []}
                      canDelete={canComment}
                      onJump={(note) => {
                        if (isProofPart(note.part)) {
                          setShowProof(true);
                        }
                        selectPlace(placeIdForPart(note.part), note.passage, partKey(note.part));
                      }}
                      onDelete={handleDeleteNote}
                    />
                  ) : null}
                </div>
              </main>
            )}
          </div>
        </div>
        <aside
          aria-label="Decision"
          className="flex min-h-0 max-lg:max-h-[45%] max-lg:data-[confirming=true]:max-h-[78%] shrink-0 flex-col lg:w-[min(31vw,380px)] lg:border-l lg:border-border-subtle lg:bg-surface-canvas"
          data-confirming={confirmOpen}
        >
          {!confirmOpen && decision.open && (
            <div className="hidden min-h-0 flex-1 overflow-y-auto lg:block divide-y divide-border-subtle [overflow-wrap:anywhere]">
              <h2 className="flex items-center gap-2 h-11 px-5 text-title3 text-ink-primary">
                <Diamond className="size-4 text-tone-warning-fg" />
                {decision.plan
                  ? "Plan review"
                  : decision.kind === "failure"
                    ? "Recovery"
                    : "Decision"}
              </h2>
              {urgent[0] && (
                <div className="space-y-2 p-5 text-label">
                  <button
                    type="button"
                    onClick={() => selectPlace("findings")}
                    className="inline-flex cursor-pointer gap-2 items-center text-tone-warning-fg hover:underline"
                  >
                    <Flag className="size-4" />
                    {urgent.length} open {urgent.length === 1 ? "finding" : "findings"} →
                  </button>
                  <p>{urgent[0].summary}</p>
                </div>
              )}
              {decision.kind !== "failure" && decision.question && decision.question !== title && (
                <div className="space-y-2 p-5">
                  <h3 className="text-caption text-ink-muted">Decision requested</h3>
                  <p className="whitespace-pre-wrap text-body text-ink-primary">
                    {decision.question}
                  </p>
                </div>
              )}
              {questions.length > 0 && activePlaceId !== "questions" && (
                <div className="p-5">
                  <button
                    type="button"
                    onClick={() => selectPlace("questions")}
                    className="cursor-pointer text-label text-tone-accent-fg hover:underline"
                  >
                    {missingReq.length
                      ? `Answer ${missingReq.length} required ${missingReq.length === 1 ? "question" : "questions"}`
                      : "Review answers"}{" "}
                    →
                  </button>
                </div>
              )}
              {decision.kind !== "failure" &&
                decision.menu.some(
                  (entry) => entry.offered && (entry.to_node || entry.next_nodes?.length),
                ) && (
                  <section className="space-y-3 p-5">
                    <h3 className="text-caption text-ink-muted">What happens next</h3>
                    {decision.menu
                      .filter(
                        (entry) => entry.offered && (entry.to_node || entry.next_nodes?.length),
                      )
                      .map((entry) => (
                        <p key={entry.option} className="text-label text-ink-primary">
                          <strong>{entry.label || entry.option}</strong> →{" "}
                          {entry.to_node || entry.next_nodes?.join(", ")}
                        </p>
                      ))}
                  </section>
                )}
              {unsent.length > 0 && (
                <div className="p-5 text-label text-ink-muted">
                  {unsent.length} private {unsent.length === 1 ? "draft" : "drafts"} in this tab
                </div>
              )}
            </div>
          )}
          <DecisionBar
            stopped={run?.status === "stopped"}
            decision={decision}
            actorKey={actorId}
            runRevision={
              runQuery.isFetching || decisionQuery.isFetching ? undefined : run?.revision
            }
            signingIssue={signingIssue}
            noteCount={decision.notes?.length ?? 0}
            unsentCount={unsent.length}
            places={places}
            openedPlaces={mergedOpenedPlaces}
            missingQuestions={missingReq}
            answerText={draft.state.answerText}
            canResolve={canApprove}
            otherDecisions={remaining.length}
            resolving={mutations.resolveDecision.isPending}
            resolveError={
              mutations.resolveDecision.variables?.decision_id === decision.id
                ? mutations.resolveDecision.error
                : null
            }
            onAnswerTextChange={draft.setAnswerText}
            onJumpToQuestions={() => selectPlace("questions")}
            onJumpToPlace={(id) => selectPlace(id)}
            onConfirmOpenChange={handleConfirmOpenChange}
            onReadAgain={() =>
              decisionQuery.refetch().then((read) => (read.isError ? undefined : read.data))
            }
            onResolve={(option, text, model) => {
              if (run?.revision === undefined) {
                return;
              }
              const answersPayload =
                questions.length > 0
                  ? buildSubmitAnswers(questions, draft.state.questionAnswers)
                  : undefined;
              mutations.resolveDecision.mutate(
                {
                  run_id: runId,
                  decision_id: decisionId,
                  option,
                  text,
                  expected_revision: run.revision,
                  ...(answersPayload ? { answers: answersPayload } : {}),
                  ...(model ? { model } : {}),
                },
                {
                  onSuccess: () => {
                    draft.resolve();
                  },
                },
              );
            }}
            containerRef={decisionBarRef}
          />
        </aside>
      </div>

      {/* Layer 3 On-Demand Proof File Drawer */}
      <EvidenceDrawer
        open={Boolean(drawerProof)}
        onOpenChange={(open) => {
          if (!open) setDrawerProof(null);
        }}
        title={drawerProof?.path ?? "Proof file"}
        {...(drawerProof ? { subtitle: `Task ${drawerProof.taskId}` } : {})}
        wide
      >
        {drawerProof ? (
          <CodeDiffViewer
            key={`drawer:${drawerProof.taskId}:${drawerProof.path}`}
            path={drawerProof.path}
            lines={splitNumberedLines(drawerProof.content)}
            part={{ kind: "proof_file", task: drawerProof.taskId, path: drawerProof.path }}
            notes={notesForPart(
              decision.notes ?? [],
              (p) =>
                p.kind === "proof_file" &&
                p.task === drawerProof.taskId &&
                p.path === drawerProof.path,
            )}
            foldProofHelpers
            selectedRange={selectedBlockKey === `drawer:${drawerProof.path}` ? selectedRange : null}
            draftText={
              draft.state.noteDrafts[
                partKey({ kind: "proof_file", task: drawerProof.taskId, path: drawerProof.path })
              ] ?? ""
            }
            canComment={canComment}
            savingNote={mutations.addNote.isPending}
            onSelectRange={(range) => {
              setSelectedBlockKey(range ? `drawer:${drawerProof.path}` : null);
              setSelectedRange(range);
            }}
            onDraftChange={(text) =>
              draft.setNoteDraft(
                partKey({ kind: "proof_file", task: drawerProof.taskId, path: drawerProof.path }),
                text,
              )
            }
            onSubmitNote={handleSubmitNote}
            onDeleteNote={handleDeleteNote}
          />
        ) : null}
      </EvidenceDrawer>
    </div>
  );
}

/** Renders inline backtick-wrapped spans cleanly as monospace code without literal backticks. */
function renderBacktickSpans(text: string) {
  const parts = text.split(/(`[^`]+`)/g);
  let cursor = 0;
  return parts.map((segment) => {
    const start = cursor;
    cursor += segment.length;
    if (segment.startsWith("`") && segment.endsWith("`") && segment.length >= 2) {
      return (
        <code key={`bt-${start}`} className="font-mono text-code text-ink-primary">
          {segment.slice(1, -1)}
        </code>
      );
    }
    return segment;
  });
}
