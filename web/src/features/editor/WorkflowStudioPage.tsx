import "./studio.css";
import { useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import {
  AlertTriangle,
  ArrowLeft,
  Check,
  CheckCircle2,
  Plus,
  Redo2,
  RefreshCw,
  Save,
  Undo2,
} from "lucide-react";
import { Popover, Tabs } from "radix-ui";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import {
  type DomainWasmEngine,
  defaultDetailForNodeKind,
  loadDomainWasm,
  type WasmDiagnostic,
  type WasmWorkflowCheckResult,
  type WorkflowEditOp,
} from "../../lib/domainWasm";
import { shortRunId } from "../../lib/format";
import { parseProjectEntry, useActiveProject, useProjectSwitchGuard } from "../../lib/project";
import { extractConflictRevision, hasMinimumRole, yuntaClient } from "../../protocol/client";
import type {
  Config,
  ConfigSourceView,
  ExpectedRevision,
  WorkflowCheckView,
  WorkflowPlace,
  WorkflowSourceView,
} from "../../protocol/generated";
import {
  currentWorkflowSourceFetchSeq,
  getWorkflowSourceSettledSeq,
  queryKeys,
  useConfig,
  useMaintenanceState,
  useProjects,
  useRun,
  useRuns,
  useWorkflowMutations,
  useWorkflowSource,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { type InspectorDraft, NodeInspector, pendingName } from "./NodeInspector";
import { dependencyCycle } from "./studioLayout";
import { type CanvasFocusRequest, WorkflowCanvas } from "./WorkflowCanvas";
import { YamlCodeEditor, type YamlScrollRequest } from "./YamlCodeEditor";

export interface EditorSearchParams {
  run?: string;
  place?: string;
}

/** Coalesces rapid YAML typing into one undo snapshot so Cmd+Z undoes bursts rather than single characters. */
const YAML_UNDO_COALESCE_MS = 400;
/** Debounces daemon `workflow.check` calls while typing to avoid flooding RPC validation on every keystroke. */
const DAEMON_CHECK_DEBOUNCE_MS = 450;

function isConfigSourceView(val: unknown): val is ConfigSourceView {
  return typeof val === "object" && val !== null && "source" in val && "scope" in val;
}

type Snapshot = { yaml: string; selected: string | null };
type InspectorTab = "properties" | "yaml" | "run";

const NODE_KINDS = [
  { kind: "agent", label: "Agent", desc: "Confined AI session with criteria" },
  { kind: "tasks", label: "Tasks", desc: "Parallel task execution from a plan" },
  { kind: "gate", label: "Gate", desc: "Human review or approval checkpoint" },
  { kind: "command", label: "Command", desc: "Deterministic check or build step" },
  { kind: "pull_request", label: "Pull Request", desc: "Open or update a forge PR" },
  { kind: "call", label: "Call", desc: "Invoke a reusable sub-workflow" },
] as const;

const NEW_WORKFLOW_TEMPLATE = `# Workflow definition
version: 1
description: Custom workflow
defaults:
  on_failure: { "*": ask }
nodes:
  plan:
    kind: gate
    ask: always
    message: Review and approve this step.
    options:
      - { id: approve, label: Approve }
`;

function isWorkflowNotFoundError(err: unknown, workflowName: string): boolean {
  if (!err || typeof err !== "object") return false;
  const candidate = err as { code?: unknown; data?: unknown };
  if (candidate.code !== "not_found") return false;
  if (!candidate.data || typeof candidate.data !== "object") return false;
  const data = candidate.data as { entity?: unknown; id?: unknown };
  return data.entity === "workflow" && data.id === workflowName;
}

function isNewWorkflowNotFound(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const candidate = err as { code?: unknown; data?: unknown };
  if (candidate.code !== "not_found") return false;
  if (candidate.data && typeof candidate.data === "object") {
    const entity = (candidate.data as { entity?: unknown }).entity;
    if (entity !== undefined && entity !== "workflow") return false;
  }
  return true;
}

function encodeSavePlace(place: WorkflowPlace): string {
  if (place.kind === "other_project") return `other:${place.project}`;
  return place.kind;
}

function decodeSavePlace(raw: string): WorkflowPlace {
  if (raw === "person") return { kind: "person" };
  if (raw.startsWith("other:")) {
    return { kind: "other_project", project: raw.slice(6) };
  }
  return { kind: "project" };
}

export function WorkflowStudioPage({
  workflowName,
  search,
}: {
  workflowName: string;
  search: EditorSearchParams;
}) {
  const navigate = useNavigate();
  const qc = useQueryClient();
  const { activeProject: project, activeWorkspace } = useActiveProject();
  const activeProject = project === "default" ? null : project;
  const isPackWorkflow = workflowName.includes("/");
  const requestedPlace = useMemo(
    () => (isPackWorkflow ? undefined : search.place ? decodeSavePlace(search.place) : undefined),
    [isPackWorkflow, search.place],
  );
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const sourceQuery = useWorkflowSource(workflowName, requestedPlace, workspaceReady);
  const projectsQuery = useProjects(workspaceReady);
  const runsQuery = useRuns(true, workspaceReady, project, activeWorkspace);
  const overlayRunQuery = useRun(search.run ?? "", workspaceReady);
  const mutations = useWorkflowMutations();

  const access = useWorkspaceAccess(workspaceReady);

  const [wasmEngine, setWasmEngine] = useState<DomainWasmEngine | null>(null);
  const [wasmError, setWasmError] = useState<string | null>(null);
  const [wasmRetryNonce, setWasmRetryNonce] = useState(0);
  const [history, setHistory] = useState<{ yaml: string; undo: Snapshot[]; redo: Snapshot[] }>({
    yaml: "",
    undo: [],
    redo: [],
  });
  const yamlText = history.yaml;
  const lastEditSourceRef = useRef<"structural" | "yaml" | null>(null);
  const lastYamlEditAtRef = useRef<number>(0);
  const [loadedKey, setLoadedKey] = useState<string | null>(null);
  const [loadedSource, setLoadedSource] = useState<string>("");
  const [revision, setRevision] = useState<string | null>(null);
  const [originPlace, setOriginPlace] = useState<WorkflowPlace | null>(null);
  const [loadedPlace, setLoadedPlace] = useState<WorkflowPlace | null>(null);
  const [savePlace, setSavePlace] = useState<WorkflowPlace>(() =>
    requestedPlace
      ? requestedPlace
      : activeProject
        ? { kind: "other_project", project: activeProject }
        : { kind: "project" },
  );

  // Pin config and daemon workflow.check to the exact project represented by the current save destination.
  const checkProject =
    savePlace.kind === "other_project"
      ? savePlace.project
      : savePlace.kind === "project"
        ? null
        : activeProject;
  const destination = savePlace.kind === "other_project" ? savePlace.project : "default";
  const writable =
    !activeWorkspace || (savePlace.kind !== "person" && access.canRunProject(destination));
  const canEdit = hasMinimumRole(initQuery.data?.role, "runner") && !isPackWorkflow && writable;
  const effectiveConfigQuery = useConfig(undefined, workspaceReady, checkProject);
  const effectiveConfig: Config | null =
    effectiveConfigQuery.data && !isConfigSourceView(effectiveConfigQuery.data)
      ? effectiveConfigQuery.data
      : null;

  const checkKey = `${checkProject ?? "default"}:${yamlText}`;
  const [daemonCheck, setDaemonCheck] = useState<{
    key: string;
    result: WorkflowCheckView;
  } | null>(null);
  const [daemonCheckError, setDaemonCheckError] = useState<string | null>(null);
  const [daemonCheckRetryNonce, setDaemonCheckRetryNonce] = useState(0);
  const daemonCheckSeqRef = useRef(0);
  const checkWorkflowMutate = mutations.checkWorkflow.mutate;

  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null);
  const [yamlScrollRequest, setYamlScrollRequest] = useState<YamlScrollRequest | null>(null);
  const yamlScrollNonceRef = useRef(0);
  const requestYamlScroll = useCallback((fromLine: number) => {
    yamlScrollNonceRef.current += 1;
    setYamlScrollRequest({ fromLine, nonce: yamlScrollNonceRef.current });
  }, []);
  const [focusRequest, setFocusRequest] = useState<CanvasFocusRequest | null>(null);
  const focusNonceRef = useRef(0);
  const requestFocus = useCallback((...ids: string[]) => {
    focusNonceRef.current += 1;
    setFocusRequest({ ids, nonce: focusNonceRef.current });
  }, []);
  const [focusEnabled, setFocusEnabled] = useState(false);
  const [draft, setDraft] = useState<InspectorDraft>({ rename: null, edit: null });
  const pending = pendingName(draft);
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>("properties");
  const [addPopoverOpen, setAddPopoverOpen] = useState(false);
  const [newNodeId, setNewNodeId] = useState("");
  const [newNodeKind, setNewNodeKind] = useState<string>("agent");
  const [editError, setEditError] = useState<string | null>(null);
  const [saveNotice, setSaveNotice] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<unknown>(null);
  const [conflictSha, setConflictSha] = useState<string | null>(null);
  const [conflictPlace, setConflictPlace] = useState<WorkflowPlace | null>(null);
  const [conflictActive, setConflictActive] = useState(false);
  const [reloadingConflict, setReloadingConflict] = useState(false);
  const [reloadError, setReloadError] = useState<unknown>(null);
  const editEpochRef = useRef<number>(0);
  const pendingPlaceNavRef = useRef<string | null>(null);
  const manualDestinationRef = useRef(false);
  const mountedRef = useRef(true);
  const currentPlaceSearchRef = useRef(search.place);
  currentPlaceSearchRef.current = search.place;
  const currentRunSearchRef = useRef(search.run);
  currentRunSearchRef.current = search.run;

  const clearInactiveWorkflowCaches = useCallback(() => {
    qc.removeQueries({ queryKey: ["workflowSource", workflowName], type: "inactive" });
  }, [qc, workflowName]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      clearInactiveWorkflowCaches();
    };
  }, [clearInactiveWorkflowCaches]);

  const prevPlaceSearchRef = useRef(search.place);
  const externalPlaceSwitchRef = useRef(false);
  useEffect(() => {
    if (prevPlaceSearchRef.current !== search.place) {
      prevPlaceSearchRef.current = search.place;
      if (pendingPlaceNavRef.current !== search.place) {
        externalPlaceSwitchRef.current = true;
        manualDestinationRef.current = false;
        clearInactiveWorkflowCaches();
        setSaveError(null);
        setReloadError(null);
        setConflictActive(false);
        setConflictSha(null);
        setConflictPlace(null);
        setOverwriteConfirmOpen(false);
        if (requestedPlace) {
          setSavePlace(requestedPlace);
        } else if (loadedPlace) {
          setSavePlace(loadedPlace);
        }
      }
    }
  }, [search.place, requestedPlace, loadedPlace, clearInactiveWorkflowCaches]);
  const conflictFloorSeqRef = useRef<number>(0);
  const conflictBaselineUpdateCountRef = useRef<number>(0);
  const conflictBaselineErrorCountRef = useRef<number>(0);
  const latestSourceUpdateCountRef = useRef<number>(0);
  const latestSourceErrorCountRef = useRef<number>(0);
  const sourceQueryKey = useMemo(
    () => queryKeys.workflowSource(workflowName, requestedPlace),
    [workflowName, requestedPlace],
  );
  // Read isFetching, dataUpdatedAt, and errorUpdatedAt so TanStack Query re-renders even when
  // a refetch resolves with identical data or fails with cached data within the same millisecond.
  const sourceQueryState = qc.getQueryState(sourceQueryKey);
  const sourceObserved =
    Number(sourceQuery.isFetching) + sourceQuery.dataUpdatedAt + sourceQuery.errorUpdatedAt >= 0;
  const sourceUpdateCount = sourceObserved ? (sourceQueryState?.dataUpdateCount ?? 0) : 0;
  const sourceErrorCount = sourceObserved ? (sourceQueryState?.errorUpdateCount ?? 0) : 0;
  latestSourceUpdateCountRef.current = sourceUpdateCount;
  latestSourceErrorCountRef.current = sourceErrorCount;
  const [overwriteConfirmOpen, setOverwriteConfirmOpen] = useState(false);

  // Lazy-load domain-wasm strictly on the Studio route, supporting clean retry after transient errors.
  // biome-ignore lint/correctness/useExhaustiveDependencies: wasmRetryNonce intentionally re-triggers loadDomainWasm
  useEffect(() => {
    let cancelled = false;
    setWasmError(null);
    void loadDomainWasm()
      .then((engine) => {
        if (!cancelled) {
          setWasmEngine(engine);
          setWasmError(null);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setWasmEngine(null);
          setInspectorTab("yaml");
          setWasmError(err instanceof Error ? err.message : String(err));
        }
      });
    return () => {
      cancelled = true;
    };
  }, [wasmRetryNonce]);

  // Hydrate YAML when workflow loads from daemon; never overwrite pending saves, reloads,
  // unsaved local edits, or a newly saved workflow, and reconcile authoritative post-conflict refreshes.
  useEffect(() => {
    if (mutations.saveWorkflow.isPending || reloadingConflict) {
      return;
    }
    if (pendingPlaceNavRef.current !== null) {
      if (search.place === pendingPlaceNavRef.current) {
        pendingPlaceNavRef.current = null;
      } else {
        return;
      }
    }
    if (conflictActive) {
      const settled = getWorkflowSourceSettledSeq(sourceQueryKey);
      const hasFreshData =
        sourceQuery.data !== undefined &&
        sourceUpdateCount > conflictBaselineUpdateCountRef.current &&
        settled.dataSeq > conflictFloorSeqRef.current;
      const hasFreshNotFound =
        sourceQuery.isError &&
        isWorkflowNotFoundError(sourceQuery.error, workflowName) &&
        sourceErrorCount > conflictBaselineErrorCountRef.current &&
        settled.errorSeq > conflictFloorSeqRef.current;

      if (hasFreshNotFound && (!hasFreshData || settled.errorSeq >= settled.dataSeq)) {
        const matchesPlace =
          conflictPlace === null ||
          (requestedPlace
            ? encodeSavePlace(requestedPlace) === encodeSavePlace(conflictPlace)
            : conflictPlace.kind === "project" || conflictPlace.kind === "person");
        conflictBaselineErrorCountRef.current = sourceErrorCount;
        clearInactiveWorkflowCaches();
        if (matchesPlace) {
          setConflictSha(null);
        }
        return;
      }
      if (hasFreshData && sourceQuery.data) {
        const placeTag = encodeSavePlace(sourceQuery.data.place);
        conflictBaselineUpdateCountRef.current = sourceUpdateCount;
        if (conflictPlace === null || encodeSavePlace(conflictPlace) === placeTag) {
          setConflictSha(sourceQuery.data.revision);
          setConflictPlace(sourceQuery.data.place);
        } else if (
          !requestedPlace &&
          conflictPlace.kind === "project" &&
          sourceQuery.data.place.kind === "person"
        ) {
          // Unqualified resolution checks the project layer before the personal layer;
          // falling through to the personal layer proves the project copy is absent.
          setConflictSha(null);
        }
        return;
      }
      return;
    }

    if (sourceQuery.isError && !isPackWorkflow) {
      // Allow authoring a brand-new workflow before any version is loaded, after switching to a
      // missing ?place=, or when an authoritative refetch confirms the loaded workflow disappeared.
      if (isNewWorkflowNotFound(sourceQuery.error)) {
        const settled = getWorkflowSourceSettledSeq(sourceQueryKey);
        if (isWorkflowNotFoundError(sourceQuery.error, workflowName) && settled.errorSeq > 0) {
          clearInactiveWorkflowCaches();
        }
        const authoritativeNotFound =
          loadedKey !== null &&
          isWorkflowNotFoundError(sourceQuery.error, workflowName) &&
          settled.errorSeq > settled.dataSeq;
        // Unqualified lookup only searches the default project and personal layers; never treat
        // an unqualified not_found as deletion of an unrelated other_project or an unsaved template.
        const resolvedOrigin =
          authoritativeNotFound &&
          originPlace !== null &&
          (originPlace.kind === "project" || originPlace.kind === "person")
            ? originPlace
            : null;
        const defaultPlace: WorkflowPlace =
          requestedPlace ??
          resolvedOrigin ??
          (activeProject ? { kind: "other_project", project: activeProject } : { kind: "project" });
        const conflictTargetPlace: WorkflowPlace = requestedPlace ??
          resolvedOrigin ?? { kind: "project" };
        const targetPrefix = `${workflowName}:${encodeSavePlace(defaultPlace)}:`;
        const targetNewKey = `${targetPrefix}new`;
        const switchedToMissingPlace =
          (requestedPlace !== undefined || externalPlaceSwitchRef.current) &&
          loadedKey !== null &&
          !loadedKey.startsWith(targetPrefix);
        const loadedDisappeared =
          authoritativeNotFound && loadedKey !== null && !loadedKey.endsWith(":new");
        if (loadedKey === null || switchedToMissingPlace || loadedDisappeared) {
          const routeSwitched = externalPlaceSwitchRef.current;
          externalPlaceSwitchRef.current = false;
          const hasLocalEdits =
            loadedKey !== null && (history.yaml !== loadedSource || pending !== null);
          if (hasLocalEdits) {
            setConflictActive(true);
            setConflictSha(null);
            setConflictPlace(conflictTargetPlace);
            if (routeSwitched || !manualDestinationRef.current) {
              setSavePlace(conflictTargetPlace);
            }
            conflictFloorSeqRef.current = currentWorkflowSourceFetchSeq();
            conflictBaselineUpdateCountRef.current = sourceUpdateCount;
            conflictBaselineErrorCountRef.current = sourceErrorCount;
            return;
          }
          setHistory({ yaml: NEW_WORKFLOW_TEMPLATE, undo: [], redo: [] });
          lastEditSourceRef.current = null;
          setLoadedSource(NEW_WORKFLOW_TEMPLATE);
          setRevision(null);
          setOriginPlace(null);
          setLoadedPlace(defaultPlace);
          if (loadedKey === null || routeSwitched || !manualDestinationRef.current) {
            setSavePlace(defaultPlace);
          }
          setConflictActive(false);
          setConflictSha(null);
          setConflictPlace(null);
          setOverwriteConfirmOpen(false);
          setLoadedKey(targetNewKey);
        } else {
          externalPlaceSwitchRef.current = false;
        }
      }
      return;
    }

    if (sourceQuery.data) {
      const placeTag = encodeSavePlace(sourceQuery.data.place);
      const key = `${workflowName}:${placeTag}:${sourceQuery.data.revision}`;
      if (loadedKey === key) {
        externalPlaceSwitchRef.current = false;
        return;
      }
      const hasLocalEdits =
        loadedKey !== null && (history.yaml !== loadedSource || pending !== null);
      if (hasLocalEdits) {
        externalPlaceSwitchRef.current = false;
        setConflictActive(true);
        if (
          !requestedPlace &&
          originPlace?.kind === "project" &&
          sourceQuery.data.place.kind === "person"
        ) {
          // Unqualified resolution fell through from project to person, proving the project copy is absent.
          setConflictSha(null);
          setConflictPlace(originPlace);
        } else {
          setConflictSha(sourceQuery.data.revision);
          setConflictPlace(sourceQuery.data.place);
        }
        conflictFloorSeqRef.current = currentWorkflowSourceFetchSeq();
        conflictBaselineUpdateCountRef.current = sourceUpdateCount;
        conflictBaselineErrorCountRef.current = sourceErrorCount;
        return;
      }
      const nextPlace = sourceQuery.data.place;
      const routeSwitchedPlace = externalPlaceSwitchRef.current;
      externalPlaceSwitchRef.current = false;
      setHistory({ yaml: sourceQuery.data.source, undo: [], redo: [] });
      lastEditSourceRef.current = null;
      setLoadedSource(sourceQuery.data.source);
      setRevision(sourceQuery.data.revision);
      setOriginPlace(nextPlace);
      setLoadedPlace(nextPlace);
      if (loadedKey === null || routeSwitchedPlace || !manualDestinationRef.current) {
        setSavePlace(nextPlace);
      }
      setLoadedKey(key);
    }
  }, [
    mutations.saveWorkflow.isPending,
    reloadingConflict,
    search.place,
    sourceQueryKey,
    sourceQuery.data,
    sourceUpdateCount,
    sourceErrorCount,
    sourceQuery.isError,
    sourceQuery.error,
    workflowName,
    isPackWorkflow,
    requestedPlace,
    activeProject,
    loadedKey,
    loadedSource,
    originPlace,
    history.yaml,
    pending,
    conflictActive,
    conflictPlace,
    clearInactiveWorkflowCaches,
  ]);

  // Run debounced authoritative daemon `workflow.check` alongside client-side WASM checking
  // so project overrides and WASM-unavailable fallback surface errors.
  // biome-ignore lint/correctness/useExhaustiveDependencies: daemonCheckRetryNonce intentionally re-triggers daemon workflow.check
  useEffect(() => {
    setDaemonCheckError(null);
    if (!workspaceReady || !yamlText.trim()) {
      setDaemonCheck(null);
      return;
    }
    const seq = ++daemonCheckSeqRef.current;
    const expectedKey = `${checkProject ?? "default"}:${yamlText}`;
    const timer = setTimeout(() => {
      checkWorkflowMutate(
        {
          source: yamlText,
          ...(checkProject ? { project: checkProject } : {}),
        },
        {
          onSuccess: (res) => {
            if (daemonCheckSeqRef.current === seq) {
              setDaemonCheckError(null);
              setDaemonCheck({ key: expectedKey, result: res });
            }
          },
          onError: (err) => {
            if (daemonCheckSeqRef.current === seq) {
              setDaemonCheck(null);
              setDaemonCheckError(err instanceof Error ? err.message : String(err));
            }
          },
        },
      );
    }, DAEMON_CHECK_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [workspaceReady, yamlText, checkProject, checkWorkflowMutate, daemonCheckRetryNonce]);

  // Client-side parse, graph extraction, and config-aware static check via domain-wasm.
  const checkResult: WasmWorkflowCheckResult | null = useMemo(() => {
    if (!wasmEngine || !yamlText) return null;
    return wasmEngine.parseAndCheckWorkflow(yamlText, effectiveConfig);
  }, [wasmEngine, yamlText, effectiveConfig]);

  const daemonCheckMatched = daemonCheck !== null && daemonCheck.key === checkKey;

  // Surface ALL diagnostics truthfully (including `known-names`), merging instant config-aware
  // WASM diagnostics with authoritative daemon `workflow.check` diagnostics.
  const diagnostics: WasmDiagnostic[] = useMemo(() => {
    const wasmDiags = (checkResult?.diagnostics ?? []).filter((d) => {
      // Wait for effective config load or avoid false empty-config known-names diagnostics when config fetch fails.
      if (
        d.rule === "known-names" &&
        !effectiveConfig &&
        (effectiveConfigQuery.isLoading || effectiveConfigQuery.isError)
      ) {
        return false;
      }
      return true;
    });
    const serverDiags: WasmDiagnostic[] = daemonCheckMatched
      ? daemonCheck.result.diagnostics.map((d) => ({
          rule: d.rule,
          start_line: Math.max(1, d.line ?? 1),
          start_col: Math.max(1, d.column ?? 1),
          message: d.message,
          fix: d.fix,
        }))
      : [];

    const merged: WasmDiagnostic[] = [];
    const seen = new Set<string>();
    for (const d of [...wasmDiags, ...serverDiags]) {
      const key = `${d.rule}:${d.start_line}:${d.message}`;
      if (!seen.has(key)) {
        seen.add(key);
        merged.push(d);
      }
    }
    return merged;
  }, [
    checkResult,
    effectiveConfig,
    effectiveConfigQuery.isLoading,
    effectiveConfigQuery.isError,
    daemonCheck,
    daemonCheckMatched,
  ]);

  const validationUnavailableReason = effectiveConfigQuery.isError
    ? "Effective configuration could not be loaded."
    : daemonCheckError
      ? `Daemon workflow check failed: ${daemonCheckError}`
      : wasmError
        ? `Workflow engine unavailable: ${wasmError}`
        : null;
  const validationConfirmedValid =
    diagnostics.length === 0 &&
    validationUnavailableReason === null &&
    effectiveConfig !== null &&
    checkResult?.ok === true &&
    daemonCheckMatched &&
    daemonCheck.result.ok;
  // Inline `workflow.check` submits YAML source without a disk path, so external prompt/file refs are not checked inline or on save.
  const hasUncheckedFileRefs = useMemo(
    () =>
      Boolean(
        checkResult?.graph?.nodes.some(
          (n) =>
            n.detail?.startsWith("file:") ||
            n.reads.some((r) => r.startsWith("file:") || r.startsWith("files:")),
        ),
      ),
    [checkResult?.graph],
  );
  const validationPending =
    Boolean(yamlText.trim()) &&
    diagnostics.length === 0 &&
    validationUnavailableReason === null &&
    !validationConfirmedValid;

  const selectedNode = useMemo(
    () => checkResult?.graph?.nodes.find((n) => n.id === selectedNodeId) ?? null,
    [checkResult?.graph, selectedNodeId],
  );

  const selectedNodeRange = useMemo(() => {
    if (!selectedNode) return null;
    return { fromLine: selectedNode.start_line, toLine: selectedNode.end_line };
  }, [selectedNode]);

  const editingLocked = !canEdit || reloadingConflict;

  const blocked = () => {
    setInspectorTab("properties");
    setEditError(`Apply or cancel ${pending} before continuing.`);
    requestAnimationFrame(() =>
      document
        .querySelector<HTMLElement>(
          draft.edit
            ? ".studio-inspector [data-pending=true] :is(input,textarea,select):enabled"
            : "#inspector-rename",
        )
        ?.focus(),
    );
  };
  const selectNode = (id: string | null, focus = true) => {
    if (pending && id !== selectedNodeId) return blocked();
    setSelectedNodeId(id);
    const hit = checkResult?.graph?.nodes.find((n) => n.id === id);
    if (hit) {
      if (focus) requestFocus(hit.id);
      requestYamlScroll(hit.start_line);
    }
  };

  const applyEditOp = (op: WorkflowEditOp, then?: WorkflowEditOp): boolean => {
    if (!wasmEngine || editingLocked) return false;
    if (op.op === "connect") {
      const cycle = dependencyCycle(checkResult?.graph?.edges ?? [], op.from, op.to);
      if (cycle) {
        setEditError(`Dependency cycle. ${cycle.join(" → ")}. Choose a node outside this path.`);
        return false;
      }
    }
    const res = wasmEngine.applyWorkflowEdit(yamlText, then ? [op, then] : op);
    if (!res.ok || res.source === undefined) {
      setEditError(res.error ?? "Unable to apply workflow edit.");
      return false;
    }
    const nextSource = res.source;
    const preview = wasmEngine.parseAndCheckWorkflow(nextSource, effectiveConfig);
    const invalid = preview.diagnostics.find(
      (d) =>
        !preview.graph ||
        (d.rule === "forward-acyclic" &&
          !checkResult?.diagnostics.some((current) => current.rule === d.rule)),
    );
    if (invalid) {
      setEditError(invalid.message);
      return false;
    }
    setEditError(null);
    if (nextSource === yamlText) return true;
    setSaveNotice(null);
    editEpochRef.current += 1;
    lastEditSourceRef.current = "structural";
    setHistory((prev) => ({
      yaml: nextSource,
      undo: [...prev.undo.slice(-49), { yaml: prev.yaml, selected: selectedNodeId }],
      redo: [],
    }));
    switch (op.op) {
      case "add_node":
        setInspectorTab("properties");
        setSelectedNodeId(op.id);
        requestFocus(op.id);
        break;
      case "rename_node":
        setSelectedNodeId(op.to);
        requestFocus(op.to);
        break;
      case "remove_node":
        setSelectedNodeId(null);
        break;
      case "connect":
      case "disconnect":
        requestFocus(op.from, op.to);
        break;
      case "set_route":
        requestFocus(op.node, op.to);
        break;
      case "update_option":
        if (op.to) requestFocus(op.gate, op.to);
        break;
      case "edit_failure_route":
        if (op.route?.action === "to") requestFocus(op.node, op.route.target);
        break;
    }
    return true;
  };

  const handleYamlChange = useCallback(
    (next: string) => {
      if (editingLocked || pending) return;
      const now = Date.now();
      const shouldPushSnapshot =
        lastEditSourceRef.current !== "yaml" ||
        now - lastYamlEditAtRef.current > YAML_UNDO_COALESCE_MS;
      lastEditSourceRef.current = "yaml";
      lastYamlEditAtRef.current = now;
      setHistory((prev) => {
        if (prev.yaml === next) {
          return prev;
        }
        editEpochRef.current += 1;
        return {
          yaml: next,
          undo: shouldPushSnapshot
            ? [...prev.undo.slice(-49), { yaml: prev.yaml, selected: selectedNodeId }]
            : prev.undo,
          redo: [],
        };
      });
      setSaveNotice(null);
    },
    [editingLocked, pending, selectedNodeId],
  );

  const restore = useCallback(
    (direction: "undo" | "redo") => {
      const last = history[direction].at(-1);
      if (editingLocked || pending || !last) return;
      lastEditSourceRef.current = null;
      editEpochRef.current += 1;
      const current = { yaml: history.yaml, selected: selectedNodeId };
      setHistory({
        yaml: last.yaml,
        undo: direction === "undo" ? history.undo.slice(0, -1) : [...history.undo, current],
        redo: direction === "redo" ? history.redo.slice(0, -1) : [...history.redo, current],
      });
      setSelectedNodeId(last.selected);
      if (last.selected) requestFocus(last.selected);
      setSaveNotice(null);
      setEditError(null);
    },
    [history, selectedNodeId, editingLocked, pending, requestFocus],
  );
  const handleUndo = useCallback(() => restore("undo"), [restore]);
  const handleRedo = useCallback(() => restore("redo"), [restore]);

  // Keyboard shortcuts: Cmd/Ctrl+Z undo, Cmd/Ctrl+Shift+Z or Ctrl+Y redo.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const key = e.key.toLowerCase();
      const isUndoRedoZ = (e.metaKey || e.ctrlKey) && key === "z";
      const isCtrlYRedo = e.ctrlKey && !e.metaKey && !e.shiftKey && key === "y";
      if (!isUndoRedoZ && !isCtrlYRedo) return;
      const target = e.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable)
      ) {
        return;
      }
      e.preventDefault();
      if (isCtrlYRedo || e.shiftKey) {
        handleRedo();
      } else {
        handleUndo();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [handleUndo, handleRedo]);

  const isDirty = yamlText !== loadedSource || pending !== null;
  useEffect(() => {
    if (!isDirty) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [isDirty]);
  useProjectSwitchGuard(
    isDirty,
    "You have unsaved workflow edits. Switching projects may affect validation and save defaults.",
  );

  const saveBlocked =
    editingLocked ||
    !!pending ||
    !yamlText.trim() ||
    mutations.saveWorkflow.isPending ||
    !checkResult?.graph ||
    diagnostics.length > 0;

  const performSave = (expectedOverride?: ExpectedRevision) => {
    if (saveBlocked) return;
    setSaveNotice(null);
    setSaveError(null);
    setReloadError(null);
    const placeAtStart = currentPlaceSearchRef.current;
    const targetSavePlace = savePlace;
    const samePlace =
      originPlace !== null && encodeSavePlace(originPlace) === encodeSavePlace(targetSavePlace);
    const expected: ExpectedRevision =
      expectedOverride ??
      (samePlace && revision ? { kind: "revision", sha256: revision } : { kind: "absent" });
    const savedYaml = yamlText;

    mutations.saveWorkflow.mutate(
      {
        name: workflowName,
        place: targetSavePlace,
        source: savedYaml,
        expected,
      },
      {
        onSuccess: (res) => {
          const buildView = (prev: WorkflowSourceView | undefined): WorkflowSourceView => ({
            name: res.name,
            place: res.place,
            revision: res.revision,
            source: savedYaml,
            gates: prev?.gates ?? {},
            inputs: prev?.inputs ?? [],
          });
          const savedKey = queryKeys.workflowSource(workflowName, res.place);
          qc.setQueryData<WorkflowSourceView>(savedKey, buildView);
          const placeTag = encodeSavePlace(res.place);
          if (!requestedPlace && placeTag === "project") {
            qc.setQueryData<WorkflowSourceView>(
              queryKeys.workflowSource(workflowName, null),
              buildView,
            );
          }
          // If the user unmounted or switched to a different ?place= route while saving,
          // do not overwrite the newer route's editor state or redirect back.
          if (!mountedRef.current || currentPlaceSearchRef.current !== placeAtStart) {
            return;
          }
          manualDestinationRef.current = false;
          setSaveError(null);
          setRevision(res.revision);
          setOriginPlace(res.place);
          setLoadedPlace(res.place);
          setSavePlace(res.place);
          setLoadedSource(savedYaml);
          setLoadedKey(`${workflowName}:${placeTag}:${res.revision}`);
          // Preserve any edits typed while the save request was in flight.
          setHistory((prev) => {
            if (prev.yaml === savedYaml) {
              lastEditSourceRef.current = null;
              return { yaml: savedYaml, undo: [], redo: [] };
            }
            return prev;
          });
          setConflictActive(false);
          setConflictSha(null);
          setConflictPlace(null);
          setOverwriteConfirmOpen(false);
          setSaveNotice(
            res.revision.startsWith("draft-pr#")
              ? `Saved to ${res.revision}.`
              : `Saved ${res.name} (${res.revision.slice(0, 10)}).`,
          );
          if (currentPlaceSearchRef.current !== placeTag) {
            pendingPlaceNavRef.current = placeTag;
            void navigate({
              to: "/editor/$workflow",
              params: { workflow: workflowName },
              search: {
                ...(currentRunSearchRef.current ? { run: currentRunSearchRef.current } : {}),
                place: placeTag,
              },
              replace: true,
            });
          }
        },
        onError: (err) => {
          const sameRoute = mountedRef.current && currentPlaceSearchRef.current === placeAtStart;
          if (!sameRoute) {
            return;
          }
          const conflictRev = extractConflictRevision(err);
          if (conflictRev !== null) {
            const liveState = qc.getQueryState(sourceQueryKey);
            conflictFloorSeqRef.current = currentWorkflowSourceFetchSeq();
            conflictBaselineUpdateCountRef.current =
              liveState?.dataUpdateCount ?? latestSourceUpdateCountRef.current;
            conflictBaselineErrorCountRef.current =
              liveState?.errorUpdateCount ?? latestSourceErrorCountRef.current;
            void qc.cancelQueries({ queryKey: sourceQueryKey });
            setSaveError(err);
            setConflictActive(true);
            setConflictSha(conflictRev.kind === "revision" ? conflictRev.sha256 : null);
            setConflictPlace(targetSavePlace);
            return;
          }
          setSaveError(err);
        },
      },
    );
  };

  const handleConflictReload = async () => {
    const editEpochAtStart = editEpochRef.current;
    const placeAtStart = currentPlaceSearchRef.current;
    const targetPlace = conflictPlace ?? requestedPlace ?? null;
    setAddPopoverOpen(false);
    setReloadingConflict(true);
    setReloadError(null);
    try {
      const sameAsRoute =
        (!targetPlace && !requestedPlace) ||
        (targetPlace !== null &&
          requestedPlace !== undefined &&
          encodeSavePlace(targetPlace) === encodeSavePlace(requestedPlace));
      let freshData: WorkflowSourceView | undefined;
      let fetchError: unknown = null;

      if (sameAsRoute) {
        const res = await sourceQuery.refetch();
        if (!mountedRef.current || currentPlaceSearchRef.current !== placeAtStart) {
          return;
        }
        if (res.isSuccess && res.data) {
          freshData = res.data;
        } else {
          fetchError = res.error ?? new Error("Failed to reload workflow.");
        }
      } else if (targetPlace) {
        try {
          const fetched = await yuntaClient.call("workflow.get", {
            name: workflowName,
            place: targetPlace,
          });
          if (!mountedRef.current || currentPlaceSearchRef.current !== placeAtStart) {
            return;
          }
          const fetchedKey = queryKeys.workflowSource(workflowName, fetched.place);
          qc.setQueryData<WorkflowSourceView>(fetchedKey, fetched);
          freshData = fetched;
        } catch (err) {
          if (!mountedRef.current || currentPlaceSearchRef.current !== placeAtStart) {
            return;
          }
          fetchError = err;
          if (isWorkflowNotFoundError(err, workflowName)) {
            const liveState = qc.getQueryState(sourceQueryKey);
            conflictFloorSeqRef.current = currentWorkflowSourceFetchSeq();
            conflictBaselineUpdateCountRef.current =
              liveState?.dataUpdateCount ?? latestSourceUpdateCountRef.current;
            conflictBaselineErrorCountRef.current =
              liveState?.errorUpdateCount ?? latestSourceErrorCountRef.current;
            void qc.cancelQueries({ queryKey: sourceQueryKey });
            clearInactiveWorkflowCaches();
            void qc.invalidateQueries({
              queryKey: sourceQueryKey,
              exact: true,
              refetchType: "none",
            });
            setConflictSha(null);
          }
        }
      }

      if (!mountedRef.current || currentPlaceSearchRef.current !== placeAtStart) {
        return;
      }
      if (fetchError) {
        if (sameAsRoute && isWorkflowNotFoundError(fetchError, workflowName)) {
          setConflictSha(null);
        }
        setReloadError(fetchError);
        return;
      }
      if (!freshData) {
        return;
      }
      // Preserve edits made concurrently if any local mutation occurred before lock took effect.
      if (editEpochRef.current !== editEpochAtStart) {
        const liveState = qc.getQueryState(sourceQueryKey);
        conflictFloorSeqRef.current = currentWorkflowSourceFetchSeq();
        conflictBaselineUpdateCountRef.current =
          liveState?.dataUpdateCount ?? latestSourceUpdateCountRef.current;
        conflictBaselineErrorCountRef.current =
          liveState?.errorUpdateCount ?? latestSourceErrorCountRef.current;
        setConflictSha(freshData.revision);
        setConflictPlace(freshData.place);
        return;
      }

      const nextPlace = freshData.place;
      const placeTag = encodeSavePlace(nextPlace);
      manualDestinationRef.current = false;
      setHistory({ yaml: freshData.source, undo: [], redo: [] });
      lastEditSourceRef.current = null;
      setLoadedSource(freshData.source);
      setRevision(freshData.revision);
      setOriginPlace(nextPlace);
      setLoadedPlace(nextPlace);
      setSavePlace(nextPlace);
      setLoadedKey(`${workflowName}:${placeTag}:${freshData.revision}`);
      setConflictActive(false);
      setConflictSha(null);
      setConflictPlace(null);
      setOverwriteConfirmOpen(false);
      setSaveError(null);
      mutations.saveWorkflow.reset();
      if (currentPlaceSearchRef.current !== placeTag) {
        pendingPlaceNavRef.current = placeTag;
        await navigate({
          to: "/editor/$workflow",
          params: { workflow: workflowName },
          search: {
            ...(currentRunSearchRef.current ? { run: currentRunSearchRef.current } : {}),
            place: placeTag,
          },
          replace: true,
        });
      }
    } finally {
      if (mountedRef.current) {
        setReloadingConflict(false);
      }
    }
  };

  if (maintenanceReason) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8">
        <MaintenanceNotice reason={maintenanceReason} />
      </main>
    );
  }

  const routeMismatch =
    requestedPlace !== undefined &&
    loadedKey !== null &&
    !loadedKey.startsWith(`${workflowName}:${encodeSavePlace(requestedPlace)}:`);

  if (sourceQuery.isLoading && (!yamlText || (routeMismatch && !isDirty))) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8">
        <LoadingSkeleton rows={4} label={`Loading workflow ${workflowName}`} />
      </main>
    );
  }

  const sourceFetchFailed =
    sourceQuery.isError &&
    (!yamlText || (routeMismatch && !isDirty)) &&
    (isPackWorkflow || !isNewWorkflowNotFound(sourceQuery.error));
  if (sourceFetchFailed) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8 space-y-4">
        <Link
          to="/editor"
          className="inline-flex items-center gap-1 text-caption text-ink-muted hover:text-ink-primary"
        >
          <ArrowLeft className="h-3.5 w-3.5" />
          <span>Back to workflows</span>
        </Link>
        <ErrorBanner error={sourceQuery.error} onRetry={() => void sourceQuery.refetch()} />
      </main>
    );
  }

  const inlineSourceFetchError =
    sourceQuery.isError && (isPackWorkflow || !isNewWorkflowNotFound(sourceQuery.error))
      ? sourceQuery.error
      : null;

  const allNodeIds = (checkResult?.graph?.nodes ?? []).map((n) => n.id);
  const matchingRuns = (runsQuery.data?.items ?? []).filter(
    (r) => r.workflow === workflowName || r.workflow.endsWith(`/${workflowName}`),
  );
  const otherProjects = activeWorkspace
    ? access.runnableProjects.filter((id) => id !== "default")
    : (projectsQuery.data?.items ?? [])
        .map((entry) => parseProjectEntry(entry).id)
        .filter((id) => id.length > 0);

  return (
    <main className="studio-page flex h-[calc(100dvh-52px)] flex-col overflow-auto bg-surface-canvas">
      {/* Studio Header Bar */}
      <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border-subtle bg-surface-base px-4 py-2">
        <div className="flex flex-wrap items-center gap-2.5 min-w-0">
          <Link
            to="/editor"
            className="inline-flex items-center gap-1 text-caption text-ink-muted hover:text-ink-primary"
          >
            <ArrowLeft className="h-3.5 w-3.5" />
            <span>Workflows</span>
          </Link>
          <span className="text-caption text-ink-muted">/</span>
          <h1 className="font-mono text-title3 text-ink-primary truncate">{workflowName}</h1>
          {isDirty ? <TonePill tone="warning">unsaved</TonePill> : null}

          {/* Config-aware domain-wasm + daemon workflow.check validation status */}
          {diagnostics.length > 0 ? (
            <Popover.Root>
              <Popover.Trigger asChild>
                <button
                  type="button"
                  className="inline-flex items-center gap-1 rounded-full border border-tone-danger-border bg-tone-danger-bg px-2 py-0.5 text-caption font-medium text-tone-danger-fg cursor-pointer"
                >
                  <AlertTriangle className="h-3.5 w-3.5" />
                  <span>
                    {diagnostics.length} {diagnostics.length === 1 ? "issue" : "issues"}
                  </span>
                </button>
              </Popover.Trigger>
              <Popover.Portal>
                <Popover.Content
                  align="start"
                  sideOffset={6}
                  className="z-50 max-w-[26rem] rounded-md border border-border-default bg-surface-overlay p-3 shadow-md space-y-2"
                >
                  <p className="text-caption font-medium text-ink-primary">Static check issues</p>
                  <ul className="max-h-60 overflow-y-auto divide-y divide-border-subtle text-caption">
                    {diagnostics.map((d) => (
                      <li key={`${d.rule}:${d.start_line}:${d.message}`} className="py-1.5">
                        <button
                          type="button"
                          onClick={() => {
                            if (d.node) {
                              selectNode(d.node);
                            } else {
                              setInspectorTab("yaml");
                              requestYamlScroll(d.start_line);
                            }
                          }}
                          className="w-full text-left hover:text-tone-accent-fg cursor-pointer"
                        >
                          <span className="font-mono text-tone-danger-fg">
                            L{d.start_line} [{d.rule}]
                          </span>{" "}
                          {d.message}
                        </button>
                      </li>
                    ))}
                  </ul>
                </Popover.Content>
              </Popover.Portal>
            </Popover.Root>
          ) : validationUnavailableReason ? (
            <span className="inline-flex items-center gap-1 text-caption text-tone-warning-fg">
              <AlertTriangle className="h-3.5 w-3.5" />
              <span>Check unavailable</span>
            </span>
          ) : validationConfirmedValid ? (
            <span
              className="inline-flex items-center gap-1 text-caption text-tone-success-fg"
              title={
                hasUncheckedFileRefs
                  ? "Syntax and config names are valid; referenced file paths are not checked inline or on save."
                  : "Validated against effective project configuration."
              }
            >
              <CheckCircle2 className="h-3.5 w-3.5" />
              <span>
                {hasUncheckedFileRefs ? "Syntax valid (file references unchecked)" : "Valid"}
              </span>
            </span>
          ) : validationPending ? (
            <span className="inline-flex items-center gap-1 text-caption text-ink-muted">
              <span>Checking…</span>
            </span>
          ) : null}
        </div>

        {/* Right Controls: Add Node, Undo/Redo, Live Run Overlay, Save Place, Save */}
        <div className="flex flex-wrap items-center gap-2">
          {canEdit ? (
            <>
              <Popover.Root open={addPopoverOpen} onOpenChange={setAddPopoverOpen}>
                <Popover.Trigger asChild>
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={reloadingConflict || !!pending || !checkResult?.graph}
                  >
                    <Plus className="h-3.5 w-3.5" />
                    <span>Add node</span>
                  </Button>
                </Popover.Trigger>
                <Popover.Portal>
                  <Popover.Content
                    align="end"
                    sideOffset={6}
                    className="z-50 w-[20rem] rounded-md border border-border-default bg-surface-overlay p-3.5 shadow-md space-y-3"
                  >
                    <p className="text-label font-medium text-ink-primary">Add workflow node</p>
                    <form
                      className="space-y-2.5"
                      onSubmit={(e) => {
                        e.preventDefault();
                        const trimmed = newNodeId.trim();
                        if (!trimmed) return;
                        if (
                          !applyEditOp({
                            op: "add_node",
                            id: trimmed,
                            kind: newNodeKind,
                            detail: defaultDetailForNodeKind(newNodeKind),
                          })
                        )
                          return;
                        setNewNodeId("");
                        setAddPopoverOpen(false);
                      }}
                    >
                      <input
                        type="text"
                        value={newNodeId}
                        onChange={(e) => setNewNodeId(e.target.value)}
                        placeholder="node-id (e.g. verify)"
                        aria-label="New node id"
                        className="w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 font-mono text-code text-ink-primary"
                      />
                      <div className="grid grid-cols-2 gap-1.5">
                        {NODE_KINDS.map((item) => (
                          <button
                            key={item.kind}
                            type="button"
                            onClick={() => setNewNodeKind(item.kind)}
                            className={`rounded-sm border p-2 text-left cursor-pointer ${
                              newNodeKind === item.kind
                                ? "border-ctrl-selected-border bg-ctrl-selected text-ink-primary"
                                : "border-border-subtle bg-surface-base text-ink-body hover:bg-ctrl-highlight"
                            }`}
                          >
                            <div className="text-caption font-medium">{item.label}</div>
                            <div className="text-caption text-ink-muted line-clamp-1">
                              {item.desc}
                            </div>
                          </button>
                        ))}
                      </div>
                      <Button
                        type="submit"
                        variant="primary"
                        size="sm"
                        disabled={!newNodeId.trim()}
                        className="w-full justify-center"
                      >
                        Insert {newNodeKind} node
                      </Button>
                    </form>
                  </Popover.Content>
                </Popover.Portal>
              </Popover.Root>

              <Button
                variant="ghost"
                size="sm"
                aria-label="Undo"
                disabled={reloadingConflict || !!pending || history.undo.length === 0}
                onClick={handleUndo}
              >
                <Undo2 className="h-3.5 w-3.5" />
              </Button>
              <Button
                variant="ghost"
                size="sm"
                aria-label="Redo"
                disabled={reloadingConflict || !!pending || history.redo.length === 0}
                onClick={handleRedo}
              >
                <Redo2 className="h-3.5 w-3.5" />
              </Button>
            </>
          ) : null}

          {matchingRuns.length > 0 ? (
            <select
              aria-label="Overlay live run"
              value={search.run ?? ""}
              onChange={(e) => {
                const nextRun = e.target.value;
                void navigate({
                  to: "/editor/$workflow",
                  params: { workflow: workflowName },
                  search: {
                    ...(search.place ? { place: search.place } : {}),
                    ...(nextRun ? { run: nextRun } : {}),
                  },
                  replace: true,
                });
              }}
              className="hidden md:inline-block rounded-sm border border-border-default bg-surface-base px-2 py-1 text-caption text-ink-primary"
            >
              <option value="">Overlay run…</option>
              {matchingRuns.slice(0, 15).map((r) => (
                <option key={r.id} value={r.id}>
                  {shortRunId(r.id)} ({r.status})
                </option>
              ))}
            </select>
          ) : null}

          {canEdit ? (
            <>
              <select
                aria-label="Save destination"
                value={encodeSavePlace(savePlace)}
                disabled={mutations.saveWorkflow.isPending || reloadingConflict}
                onChange={(e) => {
                  manualDestinationRef.current = true;
                  externalPlaceSwitchRef.current = false;
                  setSavePlace(decodeSavePlace(e.target.value));
                }}
                className="max-w-[12rem] rounded-sm border border-border-default bg-surface-base px-2 py-1 text-caption text-ink-primary disabled:opacity-60"
              >
                {!activeWorkspace || access.canRunProject("default") ? (
                  <option value="project">
                    {activeWorkspace ? "Project: default" : "This project"}
                  </option>
                ) : null}
                {!activeWorkspace ? <option value="person">Personal layer</option> : null}
                {otherProjects.map((proj) => (
                  <option key={proj} value={`other:${proj}`}>
                    Project: {proj}
                  </option>
                ))}
              </select>

              <Button
                variant="primary"
                size="sm"
                disabled={
                  saveBlocked ||
                  conflictActive ||
                  inlineSourceFetchError !== null ||
                  (requestedPlace !== undefined &&
                    loadedKey !== null &&
                    !loadedKey.startsWith(`${workflowName}:${encodeSavePlace(requestedPlace)}:`))
                }
                onClick={() => performSave()}
              >
                <Save className="h-3.5 w-3.5" />
                <span>{mutations.saveWorkflow.isPending ? "Saving…" : "Save"}</span>
              </Button>
            </>
          ) : null}
        </div>
      </div>

      {isPackWorkflow ? (
        <div
          role="status"
          className="shrink-0 border-b border-border-subtle bg-surface-subtle px-4 py-1.5 text-caption text-ink-muted"
        >
          Pack-provided workflows are read-only in Studio
          {activeProject ? " and resolve from the default project" : ""}. Copy the YAML into a new
          project or personal workflow to customize it.
        </div>
      ) : null}

      {activeWorkspace && !isPackWorkflow && !canEdit && !access.isLoading ? (
        <div
          role="status"
          className="shrink-0 border-b border-border-subtle bg-surface-subtle px-4 py-1.5 text-caption text-ink-muted"
        >
          Read-only access to {activeWorkspace} / {destination}.{" "}
          {isDirty ? "Your unsaved changes stay in this tab. " : ""}
          <Link className="underline" to="/workspace">
            Check project access
          </Link>
        </div>
      ) : null}
      {effectiveConfigQuery.isError || daemonCheckError ? (
        <div
          role="alert"
          className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-tone-warning-border bg-tone-warning-bg/50 px-4 py-2 text-caption text-tone-warning-fg"
        >
          <span>
            {effectiveConfigQuery.isError
              ? "Effective configuration could not be loaded."
              : `Daemon workflow check failed: ${daemonCheckError}`}
          </span>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => {
              if (effectiveConfigQuery.isError) {
                void effectiveConfigQuery.refetch();
              }
              setDaemonCheckRetryNonce((prev) => prev + 1);
            }}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            <span>Retry check</span>
          </Button>
        </div>
      ) : null}

      {/* Notices & Conflict Banner */}
      {wasmError ? (
        <div
          role="alert"
          className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-tone-danger-border bg-tone-danger-bg/50 px-4 py-2 text-caption text-tone-danger-fg"
        >
          <span>Workflow engine unavailable: {wasmError}. Daemon validation remains active.</span>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => setWasmRetryNonce((prev) => prev + 1)}
          >
            <RefreshCw className="h-3.5 w-3.5" />
            <span>Retry</span>
          </Button>
        </div>
      ) : null}

      {editError ? (
        <div
          role="alert"
          className="shrink-0 border-b border-tone-danger-border bg-tone-danger-bg/50 px-4 py-2 text-caption text-tone-danger-fg"
        >
          {editError}
        </div>
      ) : null}

      {saveNotice ? (
        <div
          role="status"
          className="flex shrink-0 items-center gap-2 border-b border-tone-success-border bg-tone-success-bg/40 px-4 py-1.5 text-caption text-tone-success-fg"
        >
          <Check className="h-3.5 w-3.5" />
          <span>{saveNotice}</span>
        </div>
      ) : null}

      {conflictActive ? (
        <div
          role="alert"
          className="flex shrink-0 flex-col gap-2 border-b border-tone-warning-border bg-tone-warning-bg/55 px-4 py-2 text-caption text-tone-warning-fg"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span>
              Workflow changed on disk (rev {conflictSha ? conflictSha.slice(0, 10) : "absent"}).
              Your YAML edits are preserved.
            </span>
            <div className="flex items-center gap-2">
              <Button
                variant="secondary"
                size="sm"
                disabled={editingLocked || !!pending || mutations.saveWorkflow.isPending}
                onClick={() => void handleConflictReload()}
              >
                <RefreshCw className="h-3.5 w-3.5" />
                <span>{reloadingConflict ? "Reloading…" : "Reload"}</span>
              </Button>
              <Button
                variant="primary"
                size="sm"
                disabled={saveBlocked}
                onClick={() => setOverwriteConfirmOpen(true)}
              >
                Overwrite with my YAML…
              </Button>
            </div>
          </div>
          {reloadError ? <ErrorBanner error={reloadError} /> : null}
        </div>
      ) : saveError ? (
        <div className="shrink-0 px-4 py-2">
          <ErrorBanner error={saveError} />
        </div>
      ) : null}

      {inlineSourceFetchError ? (
        <div className="shrink-0 px-4 py-2">
          <ErrorBanner error={inlineSourceFetchError} onRetry={() => void sourceQuery.refetch()} />
        </div>
      ) : sourceQuery.isLoading && routeMismatch && isDirty ? (
        <div
          role="status"
          className="shrink-0 border-b border-border-subtle bg-surface-subtle px-4 py-1.5 text-caption text-ink-muted"
        >
          Loading requested destination…
        </div>
      ) : null}

      <div className="studio-split flex flex-1 min-h-0 flex-col lg:flex-row">
        <div className="studio-graph flex min-w-0 flex-1 flex-col">
          <div className="flex items-center gap-2 px-3 py-2 bg-surface-base border-b border-border-subtle">
            <select
              aria-label="Select node"
              value={selectedNode?.id ?? ""}
              onChange={(e) => selectNode(e.target.value || null)}
              className="min-w-0 grow max-w-[18rem] rounded-sm border border-border-default bg-surface-base p-1.5 font-mono text-code text-ink-primary"
            >
              <option value="">Workflow · {allNodeIds.length} nodes</option>
              {allNodeIds.map((id) => (
                <option key={id} value={id}>
                  {id}
                </option>
              ))}
            </select>
            <Button
              size="sm"
              className="whitespace-nowrap"
              aria-pressed={focusEnabled}
              disabled={!selectedNode && !focusEnabled}
              variant={focusEnabled ? "primary" : "secondary"}
              onClick={() => setFocusEnabled(!focusEnabled)}
            >
              Focus connections
            </Button>
            <button
              type="button"
              className="studio-skip"
              onClick={(e) => {
                e.preventDefault();
                setInspectorTab("properties");
                document.querySelector<HTMLElement>('[data-inspector="properties"]')?.focus();
              }}
            >
              Jump to properties
            </button>
          </div>
          <div className="relative flex-1 min-h-0">
            {checkResult?.graph?.nodes.length ? (
              <WorkflowCanvas
                graph={checkResult.graph}
                diagnostics={diagnostics}
                selectedNodeId={selectedNodeId}
                overlayRun={search.run ? overlayRunQuery.data : undefined}
                focusEnabled={focusEnabled}
                onShowYaml={() => setInspectorTab("yaml")}
                focusRequest={focusRequest}
                readOnly={editingLocked || !!pending}
                onSelectNode={(id) => selectNode(id, false)}
                onConnectNodes={(from, to, handle) => {
                  if (handle?.startsWith("opt:"))
                    applyEditOp({
                      op: "set_route",
                      node: from,
                      option_or_failure: handle.slice(4),
                      to,
                    });
                  else applyEditOp({ op: "connect", from, to });
                }}
              />
            ) : (
              <div className="p-5 space-y-3 text-body">
                <p>
                  {wasmError
                    ? "The workflow source is available while the canvas is offline."
                    : !wasmEngine
                      ? "Loading workflow editor…"
                      : (diagnostics[0]?.message ?? "Add a node to start building the workflow.")}
                </p>
                <Button size="sm" onClick={() => setInspectorTab("yaml")}>
                  Show YAML
                </Button>
              </div>
            )}
          </div>
        </div>
        <aside
          aria-label="Workflow inspector"
          className="studio-aside lg:h-full w-full lg:w-[400px] shrink-0 border-t lg:border-t-0 lg:border-l border-border-subtle bg-surface-base"
        >
          <Tabs.Root
            value={inspectorTab}
            onValueChange={(tab) => setInspectorTab(tab as InspectorTab)}
            className="flex h-full flex-col"
          >
            <div className="flex flex-wrap items-center justify-between border-b border-border-subtle px-2">
              <Tabs.List aria-label="Inspector views" className="flex items-center">
                {(
                  [
                    ["properties", "Properties"],
                    ["yaml", "YAML"],
                    ["run", "Run"],
                  ] as const
                ).map(([tab, label]) => (
                  <Tabs.Trigger
                    value={tab}
                    key={tab}
                    data-inspector={tab}
                    onClick={() => setInspectorTab(tab)}
                    className="border-b-2 border-transparent px-3 py-2 text-label font-medium cursor-pointer text-ink-muted data-[state=active]:border-tone-accent-solid data-[state=active]:text-ink-primary"
                  >
                    {label}
                  </Tabs.Trigger>
                ))}
              </Tabs.List>
              {inspectorTab === "yaml" && (
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => {
                    const link = document.createElement("a");
                    link.href = URL.createObjectURL(
                      new Blob([yamlText], { type: "application/yaml" }),
                    );
                    link.download = `${workflowName.split("/").at(-1)}.yaml`;
                    link.click();
                    URL.revokeObjectURL(link.href);
                  }}
                >
                  Download YAML
                </Button>
              )}
            </div>
            {pending && inspectorTab !== "properties" && (
              <div
                role="status"
                className="p-2 bg-tone-warning-bg text-tone-warning-fg text-caption"
              >
                Apply or cancel {pending} before editing YAML.{" "}
                <Button size="sm" onClick={() => setInspectorTab("properties")}>
                  Return to properties
                </Button>
              </div>
            )}
            <Tabs.Content
              value="properties"
              forceMount
              className="flex-1 min-h-0 overflow-y-auto data-[state=inactive]:hidden"
            >
              <NodeInspector
                key={selectedNode?.id ?? ""}
                node={selectedNode}
                allNodeIds={allNodeIds}
                edges={checkResult?.graph?.edges ?? []}
                rootProperties={checkResult?.graph?.properties ?? []}
                faults={diagnostics.filter((d) => d.node === selectedNode?.id)}
                readOnly={editingLocked || !checkResult?.graph}
                draft={draft}
                onDraft={(next) => {
                  setDraft(next);
                  setEditError(null);
                  setSaveNotice(null);
                }}
                onApplyEdit={applyEditOp}
                onSelect={selectNode}
                onBlocked={blocked}
              />
            </Tabs.Content>
            <Tabs.Content
              forceMount
              value="yaml"
              className="flex-1 min-h-0 overflow-auto data-[state=inactive]:hidden"
            >
              <YamlCodeEditor
                value={yamlText}
                readOnly={editingLocked || !!pending}
                visible={inspectorTab === "yaml"}
                selectedRange={selectedNodeRange}
                scrollRequest={yamlScrollRequest}
                onChange={handleYamlChange}
                onUndo={handleUndo}
                onRedo={handleRedo}
                onCursorLineChange={(lineNo) => {
                  const hit = checkResult?.graph?.nodes.find(
                    (n) => lineNo >= n.start_line && lineNo <= n.end_line,
                  );
                  if (!pending && hit && hit.id !== selectedNodeId) {
                    setSelectedNodeId(hit.id);
                  }
                }}
              />
            </Tabs.Content>
            <Tabs.Content value="run" className="flex-1 min-h-0 overflow-auto">
              <div className="space-y-3 p-4 text-body">
                {!search.run ? (
                  <p className="text-caption text-ink-muted">
                    Choose a run in the header overlay menu to inspect per-node visits and states.
                  </p>
                ) : overlayRunQuery.isLoading ? (
                  <LoadingSkeleton rows={3} label="Loading run overlay" />
                ) : overlayRunQuery.data ? (
                  <ul className="divide-y divide-border-subtle border-y border-border-subtle">
                    {overlayRunQuery.data.route.nodes.map((rn) => (
                      <li
                        key={rn.path}
                        className="flex items-center justify-between gap-2 py-2 font-mono text-code"
                      >
                        <button
                          type="button"
                          onClick={() => {
                            selectNode(rn.path);
                          }}
                          className="text-left text-ink-primary hover:text-tone-accent-fg cursor-pointer"
                        >
                          {rn.path}
                        </button>
                        <div className="flex items-center gap-2 text-caption text-ink-muted">
                          <span>{rn.status}</span>
                          <span>×{rn.visits}</span>
                        </div>
                      </li>
                    ))}
                  </ul>
                ) : null}
              </div>
            </Tabs.Content>
          </Tabs.Root>
        </aside>
      </div>

      <ConfirmModal
        open={overwriteConfirmOpen}
        onOpenChange={(open) => {
          setOverwriteConfirmOpen(open);
          if (!open) {
            setSaveError(null);
            mutations.saveWorkflow.reset();
          }
        }}
        title={`Overwrite ${workflowName}?`}
        description="Saving replaces the workflow file at the selected destination with your local YAML edits."
        confirmLabel="Overwrite file"
        confirmTone="danger"
        busy={mutations.saveWorkflow.isPending}
        disabled={saveBlocked}
        revisionKey={`${encodeSavePlace(savePlace)}:${
          conflictPlace && encodeSavePlace(conflictPlace) === encodeSavePlace(savePlace)
            ? (conflictSha ?? "absent")
            : originPlace && encodeSavePlace(originPlace) === encodeSavePlace(savePlace)
              ? (revision ?? "absent")
              : "absent"
        }`}
        onConfirm={() => {
          const conflictMatchesDestination =
            conflictPlace !== null && encodeSavePlace(conflictPlace) === encodeSavePlace(savePlace);
          const originMatchesDestination =
            originPlace !== null && encodeSavePlace(originPlace) === encodeSavePlace(savePlace);
          // When conflict matches the target destination, honor confirmed absence (`conflictSha === null`) rather than looping on stale origin revision.
          const expected: ExpectedRevision = conflictMatchesDestination
            ? conflictSha
              ? { kind: "revision", sha256: conflictSha }
              : { kind: "absent" }
            : originMatchesDestination && revision
              ? { kind: "revision", sha256: revision }
              : { kind: "absent" };
          performSave(expected);
        }}
      >
        {saveError ? <ErrorBanner error={saveError} /> : null}
        <p className="font-mono text-caption text-ink-muted">
          Target destination: {encodeSavePlace(savePlace)} · Disk revision:{" "}
          {conflictPlace && encodeSavePlace(conflictPlace) === encodeSavePlace(savePlace)
            ? (conflictSha ?? "absent")
            : originPlace && encodeSavePlace(originPlace) === encodeSavePlace(savePlace)
              ? (revision ?? "absent")
              : "absent"}
        </p>
      </ConfirmModal>
    </main>
  );
}
