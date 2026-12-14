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
import { Popover } from "radix-ui";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ErrorBanner, LoadingSkeleton, MaintenanceNotice } from "../../components/StateNotice";
import { Button, TonePill } from "../../components/ui";
import {
  type DomainWasmEngine,
  defaultDetailForNodeKind,
  loadDomainWasm,
  type WasmWorkflowCheckResult,
  type WorkflowEditOp,
} from "../../lib/domainWasm";
import { shortRunId } from "../../lib/format";
import { extractConflictFoundSha, hasMinimumRole, isConflictError } from "../../protocol/client";
import type { ExpectedRevision, WorkflowPlace, WorkflowSourceView } from "../../protocol/generated";
import {
  queryKeys,
  useMaintenanceState,
  useProjects,
  useRun,
  useRuns,
  useWorkflowMutations,
  useWorkflowSource,
} from "../../protocol/queries";
import { NodeInspector } from "./NodeInspector";
import { buildStudioFlowElements } from "./studioLayout";
import { type CanvasFocusRequest, WorkflowCanvas } from "./WorkflowCanvas";
import { YamlCodeEditor } from "./YamlCodeEditor";

export interface EditorSearchParams {
  run?: string;
}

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
  const { initQuery, maintenanceReason, workspaceReady } = useMaintenanceState();
  const sourceQuery = useWorkflowSource(workflowName, undefined, workspaceReady);
  const projectsQuery = useProjects(workspaceReady);
  const runsQuery = useRuns(true, workspaceReady);
  const overlayRunQuery = useRun(search.run ?? "", workspaceReady);
  const mutations = useWorkflowMutations();

  const canEdit = hasMinimumRole(initQuery.data?.role, "runner");

  const [wasmEngine, setWasmEngine] = useState<DomainWasmEngine | null>(null);
  const [wasmError, setWasmError] = useState<string | null>(null);
  const [history, setHistory] = useState<{ yaml: string; undo: string[]; redo: string[] }>({
    yaml: "",
    undo: [],
    redo: [],
  });
  const yamlText = history.yaml;
  const [loadedKey, setLoadedKey] = useState<string | null>(null);
  const [loadedSource, setLoadedSource] = useState<string>("");
  const [revision, setRevision] = useState<string | null>(null);
  const [originPlace, setOriginPlace] = useState<WorkflowPlace | null>(null);
  const [savePlace, setSavePlace] = useState<WorkflowPlace>({ kind: "project" });

  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null);
  const [focusRequest, setFocusRequest] = useState<CanvasFocusRequest | null>(null);
  const focusNonceRef = useRef(0);
  const requestFocus = useCallback((id: string) => {
    focusNonceRef.current += 1;
    setFocusRequest({ id, nonce: focusNonceRef.current });
  }, []);
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>("properties");
  const [addPopoverOpen, setAddPopoverOpen] = useState(false);
  const [newNodeId, setNewNodeId] = useState("");
  const [newNodeKind, setNewNodeKind] = useState<string>("agent");
  const [editError, setEditError] = useState<string | null>(null);
  const [saveNotice, setSaveNotice] = useState<string | null>(null);
  const [conflictSha, setConflictSha] = useState<string | null>(null);
  const [conflictActive, setConflictActive] = useState(false);

  // Lazy-load domain-wasm strictly on the Studio route.
  useEffect(() => {
    let cancelled = false;
    void loadDomainWasm()
      .then((engine) => {
        if (!cancelled) {
          setWasmEngine(engine);
          setWasmError(null);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setWasmError(err instanceof Error ? err.message : String(err));
        }
      });
    return () => {
      cancelled = true;
    };
  }, []);

  // Hydrate YAML when workflow loads from daemon; never overwrite unsaved local edits on background refetch.
  useEffect(() => {
    if (sourceQuery.data) {
      const key = `${workflowName}:${sourceQuery.data.revision}`;
      if (loadedKey === key) return;
      const sameWorkflow = Boolean(loadedKey?.startsWith(`${workflowName}:`));
      const hasLocalEdits = sameWorkflow && history.yaml !== loadedSource;
      if (hasLocalEdits) {
        setConflictActive(true);
        setConflictSha(sourceQuery.data.revision);
        return;
      }
      if (!conflictActive) {
        setHistory({ yaml: sourceQuery.data.source, undo: [], redo: [] });
        setLoadedSource(sourceQuery.data.source);
        setRevision(sourceQuery.data.revision);
        setOriginPlace(sourceQuery.data.place);
        setSavePlace(sourceQuery.data.place);
        setLoadedKey(key);
      }
    } else if (sourceQuery.isError && loadedKey !== `${workflowName}:new`) {
      // Allow authoring a brand-new workflow when workflow.get returns not_found.
      const err = sourceQuery.error as { code?: string };
      if (err?.code === "not_found") {
        setHistory({ yaml: NEW_WORKFLOW_TEMPLATE, undo: [], redo: [] });
        setLoadedSource(NEW_WORKFLOW_TEMPLATE);
        setRevision(null);
        setOriginPlace(null);
        setSavePlace({ kind: "project" });
        setLoadedKey(`${workflowName}:new`);
      }
    }
  }, [
    sourceQuery.data,
    sourceQuery.isError,
    sourceQuery.error,
    workflowName,
    loadedKey,
    loadedSource,
    history.yaml,
    conflictActive,
  ]);

  // 0ms client-side parse, graph extraction, and static check via domain-wasm!
  const checkResult: WasmWorkflowCheckResult | null = useMemo(() => {
    if (!wasmEngine || !yamlText) return null;
    return wasmEngine.parseAndCheckWorkflow(yamlText);
  }, [wasmEngine, yamlText]);

  // Separate structural check faults from config-only runner/command name hints.
  const structuralDiagnostics = useMemo(
    () => (checkResult?.diagnostics ?? []).filter((d) => d.rule !== "known-names"),
    [checkResult],
  );

  const flow = useMemo(
    () =>
      buildStudioFlowElements({
        graph: checkResult?.graph,
        diagnostics: structuralDiagnostics,
        selectedNodeId,
        overlayRun: search.run ? overlayRunQuery.data : undefined,
      }),
    [checkResult?.graph, structuralDiagnostics, selectedNodeId, search.run, overlayRunQuery.data],
  );

  const selectedNode = useMemo(
    () => checkResult?.graph?.nodes.find((n) => n.id === selectedNodeId) ?? null,
    [checkResult?.graph, selectedNodeId],
  );

  const selectedNodeRange = useMemo(() => {
    if (!selectedNode) return null;
    return { fromLine: selectedNode.start_line, toLine: selectedNode.end_line };
  }, [selectedNode]);

  const applyEditOp = useCallback(
    (op: WorkflowEditOp) => {
      if (!wasmEngine || !canEdit) return;
      setEditError(null);
      setSaveNotice(null);
      const res = wasmEngine.applyWorkflowEdit(yamlText, op);
      if (res.ok && typeof res.source === "string") {
        const nextSource = res.source;
        setHistory((prev) => ({
          yaml: nextSource,
          undo: [...prev.undo.slice(-49), prev.yaml],
          redo: [],
        }));
        if (op.op === "add_node") {
          setSelectedNodeId(op.id);
          requestFocus(op.id);
        } else if (op.op === "rename_node") {
          setSelectedNodeId(op.to);
        } else if (op.op === "remove_node" && selectedNodeId === op.id) {
          setSelectedNodeId(null);
        }
      } else {
        setEditError(res.error ?? "Unable to apply workflow edit.");
      }
    },
    [wasmEngine, canEdit, yamlText, selectedNodeId, requestFocus],
  );

  const handleUndo = useCallback(() => {
    setHistory((prev) => {
      const last = prev.undo.at(-1);
      if (last === undefined) return prev;
      return {
        yaml: last,
        undo: prev.undo.slice(0, -1),
        redo: [...prev.redo, prev.yaml],
      };
    });
  }, []);

  const handleRedo = useCallback(() => {
    setHistory((prev) => {
      const last = prev.redo.at(-1);
      if (last === undefined) return prev;
      return {
        yaml: last,
        undo: [...prev.undo, prev.yaml],
        redo: prev.redo.slice(0, -1),
      };
    });
  }, []);

  // Keyboard shortcuts: Cmd/Ctrl+Z undo, Cmd/Ctrl+Shift+Z redo.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.key.toLowerCase() !== "z") return;
      const target = e.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable)
      ) {
        return;
      }
      e.preventDefault();
      if (e.shiftKey) {
        handleRedo();
      } else {
        handleUndo();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [handleUndo, handleRedo]);

  const isDirty = sourceQuery.data ? yamlText !== sourceQuery.data.source : yamlText.length > 0;

  const performSave = (expectedOverride?: ExpectedRevision) => {
    setSaveNotice(null);
    const samePlace =
      originPlace !== null && encodeSavePlace(originPlace) === encodeSavePlace(savePlace);
    const expected: ExpectedRevision =
      expectedOverride ??
      (samePlace && revision ? { kind: "revision", sha256: revision } : { kind: "absent" });

    mutations.saveWorkflow.mutate(
      {
        name: workflowName,
        place: savePlace,
        source: yamlText,
        expected,
      },
      {
        onSuccess: (res) => {
          const savedYaml = yamlText;
          qc.setQueryData<WorkflowSourceView>(
            queryKeys.workflowSource(workflowName, null),
            (prev) =>
              prev
                ? {
                    ...prev,
                    source: savedYaml,
                    revision: res.revision,
                    place: res.place,
                  }
                : prev,
          );
          setRevision(res.revision);
          setOriginPlace(res.place);
          setSavePlace(res.place);
          setLoadedSource(savedYaml);
          setLoadedKey(`${workflowName}:${res.revision}`);
          setHistory({ yaml: savedYaml, undo: [], redo: [] });
          setConflictActive(false);
          setConflictSha(null);
          setSaveNotice(
            res.revision.startsWith("draft-pr#")
              ? `Saved to ${res.revision}.`
              : `Saved ${res.name} (${res.revision.slice(0, 10)}).`,
          );
        },
        onError: (err) => {
          if (isConflictError(err)) {
            setConflictActive(true);
            setConflictSha(extractConflictFoundSha(err));
          }
        },
      },
    );
  };

  if (maintenanceReason) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8">
        <MaintenanceNotice reason={maintenanceReason} />
      </main>
    );
  }

  if (sourceQuery.isLoading && !yamlText) {
    return (
      <main className="mx-auto w-full max-w-5xl px-4 py-8">
        <LoadingSkeleton rows={4} label={`Loading workflow ${workflowName}`} />
      </main>
    );
  }

  const allNodeIds = (checkResult?.graph?.nodes ?? []).map((n) => n.id);
  const matchingRuns = (runsQuery.data?.items ?? []).filter(
    (r) => r.workflow === workflowName || r.workflow.endsWith(`/${workflowName}`),
  );
  const otherProjects = (projectsQuery.data?.items ?? []).map((entry) => {
    const eq = entry.indexOf("=");
    return eq > 0 ? entry.slice(0, eq) : entry;
  });

  return (
    <div className="flex h-[calc(100dvh-52px)] flex-col overflow-hidden bg-surface-canvas">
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

          {/* 0ms domain-wasm validation popover */}
          {checkResult ? (
            structuralDiagnostics.length === 0 ? (
              <span className="inline-flex items-center gap-1 text-caption text-tone-success-fg">
                <CheckCircle2 className="h-3.5 w-3.5" />
                <span>Valid</span>
              </span>
            ) : (
              <Popover.Root>
                <Popover.Trigger asChild>
                  <button
                    type="button"
                    className="inline-flex items-center gap-1 rounded-full border border-tone-danger-border bg-tone-danger-bg px-2 py-0.5 text-caption font-medium text-tone-danger-fg cursor-pointer"
                  >
                    <AlertTriangle className="h-3.5 w-3.5" />
                    <span>
                      {structuralDiagnostics.length}{" "}
                      {structuralDiagnostics.length === 1 ? "issue" : "issues"}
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
                      {structuralDiagnostics.map((d) => (
                        <li key={`${d.rule}:${d.start_line}:${d.message}`} className="py-1.5">
                          <button
                            type="button"
                            onClick={() => {
                              if (d.node) {
                                setSelectedNodeId(d.node);
                                requestFocus(d.node);
                              } else {
                                setInspectorTab("yaml");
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
            )
          ) : null}
        </div>

        {/* Right Controls: Add Node, Undo/Redo, Live Run Overlay, Save Place, Save */}
        <div className="flex flex-wrap items-center gap-2">
          {canEdit ? (
            <>
              <Popover.Root open={addPopoverOpen} onOpenChange={setAddPopoverOpen}>
                <Popover.Trigger asChild>
                  <Button variant="secondary" size="sm">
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
                        applyEditOp({
                          op: "add_node",
                          id: trimmed,
                          kind: newNodeKind,
                          detail: defaultDetailForNodeKind(newNodeKind),
                        });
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
                disabled={history.undo.length === 0}
                onClick={handleUndo}
              >
                <Undo2 className="h-3.5 w-3.5" />
              </Button>
              <Button
                variant="ghost"
                size="sm"
                aria-label="Redo"
                disabled={history.redo.length === 0}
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
                  search: nextRun ? { run: nextRun } : {},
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
                onChange={(e) => setSavePlace(decodeSavePlace(e.target.value))}
                className="hidden sm:inline-block rounded-sm border border-border-default bg-surface-base px-2 py-1 text-caption text-ink-primary"
              >
                <option value="project">This project</option>
                <option value="person">Personal layer</option>
                {otherProjects.map((proj) => (
                  <option key={proj} value={`other:${proj}`}>
                    Project: {proj}
                  </option>
                ))}
              </select>

              <Button
                variant="primary"
                size="sm"
                disabled={mutations.saveWorkflow.isPending || !yamlText.trim()}
                onClick={() => performSave()}
              >
                <Save className="h-3.5 w-3.5" />
                <span>{mutations.saveWorkflow.isPending ? "Saving…" : "Save"}</span>
              </Button>
            </>
          ) : null}
        </div>
      </div>

      {/* Notices & Conflict Banner */}
      {wasmError ? (
        <div className="shrink-0 border-b border-tone-danger-border bg-tone-danger-bg/50 px-4 py-2 text-caption text-tone-danger-fg">
          Workflow engine unavailable: {wasmError}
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
          className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-b border-tone-warning-border bg-tone-warning-bg/55 px-4 py-2 text-caption text-tone-warning-fg"
        >
          <span>
            Workflow changed on disk (rev {conflictSha?.slice(0, 10) ?? "unknown"}). Your YAML edits
            are preserved.
          </span>
          <div className="flex items-center gap-2">
            <Button
              variant="secondary"
              size="sm"
              onClick={() => {
                setConflictActive(false);
                setConflictSha(null);
                setLoadedKey(null);
                void sourceQuery.refetch();
              }}
            >
              <RefreshCw className="h-3.5 w-3.5" />
              <span>Reload</span>
            </Button>
            <Button
              variant="primary"
              size="sm"
              onClick={() =>
                performSave(
                  conflictSha ? { kind: "revision", sha256: conflictSha } : { kind: "absent" },
                )
              }
            >
              Overwrite with my YAML
            </Button>
          </div>
        </div>
      ) : mutations.saveWorkflow.isError ? (
        <div className="shrink-0 px-4 py-2">
          <ErrorBanner error={mutations.saveWorkflow.error} />
        </div>
      ) : null}

      {/* Main Split: XYFlow Canvas + Right Inspector/YAML Panel */}
      <div className="flex flex-1 min-h-0 flex-col lg:flex-row overflow-hidden">
        <div className="relative flex-1 min-h-[300px] min-w-0">
          <WorkflowCanvas
            nodes={flow.nodes}
            edges={flow.edges}
            focusRequest={focusRequest}
            readOnly={!canEdit}
            onSelectNode={(id) => setSelectedNodeId(id)}
            onConnectNodes={(from, to, sourceHandle) => {
              if (sourceHandle?.startsWith("opt:")) {
                const optionId = sourceHandle.slice(4);
                applyEditOp({
                  op: "set_route",
                  node: from,
                  option_or_failure: optionId,
                  to,
                });
              } else {
                applyEditOp({ op: "connect", from, to });
              }
            }}
          />
          <p className="sm:hidden border-t border-border-subtle bg-surface-base px-4 py-2 text-caption text-ink-muted">
            Open Workflow Studio on a wider screen for full side-by-side editing.
          </p>
        </div>

        {/* Right Inspector Panel (Properties · YAML · Run) */}
        <aside
          aria-label="Workflow inspector"
          className="flex h-[42vh] lg:h-full w-full lg:w-[400px] shrink-0 flex-col border-t lg:border-t-0 lg:border-l border-border-subtle bg-surface-base"
        >
          <div
            role="tablist"
            aria-label="Inspector views"
            className="flex shrink-0 items-center border-b border-border-subtle px-2"
          >
            {(
              [
                ["properties", "Properties"],
                ["yaml", "YAML"],
                ["run", "Run"],
              ] as const
            ).map(([tab, label]) => (
              <button
                key={tab}
                role="tab"
                type="button"
                aria-selected={inspectorTab === tab}
                onClick={() => setInspectorTab(tab)}
                className={`border-b-2 px-3 py-2 text-label font-medium cursor-pointer ${
                  inspectorTab === tab
                    ? "border-tone-accent-solid text-ink-primary"
                    : "border-transparent text-ink-muted hover:text-ink-primary"
                }`}
              >
                {label}
              </button>
            ))}
          </div>

          <div className="flex-1 min-h-0 overflow-y-auto">
            {inspectorTab === "properties" ? (
              <NodeInspector
                node={selectedNode}
                allNodeIds={allNodeIds}
                faults={structuralDiagnostics.filter((d) => d.node === selectedNode?.id)}
                readOnly={!canEdit}
                onApplyEdit={applyEditOp}
              />
            ) : inspectorTab === "yaml" ? (
              <YamlCodeEditor
                value={yamlText}
                readOnly={!canEdit}
                selectedRange={selectedNodeRange}
                onChange={(next) => {
                  setHistory((prev) => ({ ...prev, yaml: next }));
                  setSaveNotice(null);
                }}
                onCursorLineChange={(lineNo) => {
                  const hit = checkResult?.graph?.nodes.find(
                    (n) => lineNo >= n.start_line && lineNo <= n.end_line,
                  );
                  if (hit && hit.id !== selectedNodeId) {
                    setSelectedNodeId(hit.id);
                  }
                }}
              />
            ) : (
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
                            setSelectedNodeId(rn.path);
                            requestFocus(rn.path);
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
            )}
          </div>
        </aside>
      </div>
    </div>
  );
}
