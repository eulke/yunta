import {
  focusManager,
  keepPreviousData,
  onlineManager,
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { isLive } from "../lib/format";
import { useActiveProject } from "../lib/project";
import { resolveProjectAccess, resolveWorkspacePermissions } from "../lib/workspaceAccess";
import {
  extractConflictRevision,
  isUnauthenticatedError,
  YuntaRpcError,
  yuntaClient,
} from "./client";
import type {
  AccountLink,
  AdoptionPromoteParams,
  ConfigCheckParams,
  ConfigSaveParams,
  ConfigSourceView,
  DecisionGetParams,
  InitiativeDefineParams,
  InitiativeStartParams,
  KnowledgeGetParams,
  KnowledgeSearchParams,
  KnowledgeSyncParams,
  KnownBridge,
  LearningDismissParams,
  LearningTriggerParams,
  MergeQueueEnqueueParams,
  MergeQueueEvictParams,
  MergeQueueItemIdParams,
  MergeQueueStatusView,
  MethodParams,
  MethodResult,
  MetricsSummaryParams,
  MigrationApplyParams,
  MigrationDomain,
  PackParams,
  PolicySaveParams,
  ProjectInitParams,
  ProviderPricesView,
  ProviderProbeParams,
  Rate,
  Refresh,
  RunDeleteParams,
  RunGrantParams,
  RunGrantPreviewParams,
  RunIdParams,
  RunPruneParams,
  RunRequest,
  RunResumeParams,
  RunView,
  SettingsOwner,
  SubscriptionEvent,
  WorkflowCheckParams,
  WorkflowPlace,
  WorkflowSaveParams,
  Workspace,
  WorkspacePreviewParams,
} from "./generated";
import { askAboutRuns, isOlder, runIsTold } from "./toldRuns";
import { type WsConnectionState, YuntaWsStream } from "./ws";

export type OrganizationRecord = MethodResult<"organization.list">["items"][number];
export type TeamRecord = MethodResult<"team.list">["items"][number];
export type WorkspaceAutomation = NonNullable<Workspace["automations"]>[number];
export type WorkspaceWorkflowItem = MethodResult<"workspace.workflows">["items"][number];
export type WorkDiagnoseParams = MethodParams<"work.diagnose">;
export type WorkDiagnoseSuggestion = MethodResult<"work.diagnose">["suggestions"][number];

export const queryKeys = {
  initialize: ["initialize"] as const,
  runs: (all: boolean, project?: string | null) =>
    project ? (["runs", { all, project }] as const) : (["runs", { all }] as const),
  run: (runId: string) => ["run", runId] as const,
  runEvents: (runId: string) => ["runEvents", runId] as const,
  runReceipt: (runId: string) => ["runReceipt", runId] as const,
  runVerify: (runId: string) => ["runVerify", runId] as const,
  runPlan: (runId: string, document: string | null, told: number) =>
    ["runPlan", runId, document, told] as const,
  runChanges: (runId: string, path: string, head: string) =>
    ["runChanges", runId, path, head] as const,
  decision: (runId: string, decisionId: string) => ["decision", runId, decisionId] as const,
  workflows: ["workflows"] as const,
  workflowsFor: (project?: string | null) =>
    project ? (["workflows", { project }] as const) : (["workflows"] as const),
  workflowSource: (name: string, place?: WorkflowPlace | null) =>
    ["workflowSource", name, place ?? null] as const,
  workflowGraph: (workflow: string | null, runId: string | null, project?: string | null) =>
    project
      ? (["workflowGraph", { workflow, runId, project }] as const)
      : (["workflowGraph", { workflow, runId }] as const),
  projects: ["projects"] as const,
  /** Under `projects`, so what refreshes the list refreshes the one read whole. */
  project: (name?: string | null) => ["projects", "whole", name ?? null] as const,
  organizations: ["organizations"] as const,
  teams: ["teams"] as const,
  bridges: ["bridges"] as const,
  accountLinks: ["accountLinks"] as const,
  workspaces: ["workspaces"] as const,
  workspaceEnabled: ["workspaceEnabled"] as const,
  workspaceWorkflows: (workspace: string | null) => ["workspaceWorkflows", workspace] as const,
  workItems: ["workItems"] as const,
  workItemDetail: (id: string, workspace?: string | null) =>
    ["workItemDetail", workspace ?? null, id] as const,
  mergeQueue: (projectId?: string) => ["mergeQueue", projectId ?? null] as const,
  mergeQueueVerify: (itemId: string) => ["mergeQueueVerify", itemId] as const,
  initiatives: ["initiatives"] as const,
  initiative: (id: string) => ["initiative", id] as const,
  packs: (global: boolean, project?: string | null) =>
    !global && project
      ? (["packs", { global, project }] as const)
      : (["packs", { global }] as const),
  providers: ["providers"] as const,
  prices: (project?: string | null) => ["providerPrices", project ?? null] as const,
  quotas: (project?: string | null) => ["providerQuotas", project ?? null] as const,
  workflowUsage: (workflow: string, project?: string | null) =>
    ["workflowUsage", workflow, project ?? null] as const,
  grantPreview: (params: RunGrantPreviewParams) => ["grantPreview", params] as const,
  daemonStatus: ["daemonStatus"] as const,
  policyStatus: ["policyStatus"] as const,
  projectSources: ["projectSources"] as const,
  pullRequestDelivery: ["pullRequestDelivery"] as const,
  config: (scope?: string, project?: string | null) =>
    project && scope !== "person"
      ? (["config", scope ?? "effective", { project }] as const)
      : (["config", scope ?? "effective"] as const),
  outsidePlanWays: (project: string | null) => ["outsidePlanWays", project] as const,
  preflight: (run: RunRequest) => ["preflight", run] as const,
  projectInitPreview: ["projectInitPreview"] as const,
  projectInitPreviewFor: (project?: string | null) =>
    project ? (["projectInitPreview", { project }] as const) : (["projectInitPreview"] as const),
  migrationPlan: (domain?: MigrationDomain) => ["migrationPlan", domain ?? "all"] as const,
  adoptionStatus: (packRef?: string, projectId?: string | null) =>
    projectId
      ? (["adoptionStatus", packRef ?? null, { project: projectId }] as const)
      : (["adoptionStatus", packRef ?? null] as const),
  metricsSummary: ["metricsSummary"] as const,
  metricsSummaryFor: (params?: MetricsSummaryParams) =>
    params && (params.since_ms != null || params.until_ms != null || params.project)
      ? ([
          "metricsSummary",
          {
            since_ms: params.since_ms ?? null,
            until_ms: params.until_ms ?? null,
            project: params.project ?? null,
          },
        ] as const)
      : (["metricsSummary"] as const),
  metricsFlaky: ["metricsFlaky"] as const,
  knowledgeSources: ["knowledgeSources"] as const,
  knowledgeSearch: (query: string, sourceId?: string, projectId?: string | null) =>
    projectId
      ? (["knowledgeSearch", { query, sourceId: sourceId ?? null, projectId }] as const)
      : (["knowledgeSearch", { query, sourceId: sourceId ?? null }] as const),
  knowledgeDoc: (
    sourceId: string,
    path: string,
    startLine?: number,
    maxLines?: number,
    projectId?: string | null,
  ) =>
    projectId
      ? (["knowledgeDoc", sourceId, path, startLine ?? 1, maxLines ?? null, { projectId }] as const)
      : (["knowledgeDoc", sourceId, path, startLine ?? 1, maxLines ?? null] as const),
  learningProposals: ["learningProposals"] as const,
  learningSignals: ["learningSignals"] as const,
};

export interface RealtimeContextValue {
  connectionState: WsConnectionState;
  authError: YuntaRpcError | null;
  wsError: YuntaRpcError | null;
  clearAuthError: () => void;
  reconnectRealtime: () => void;
  subscribeTopic: (topic: string, sinceRevision?: number) => () => void;
  /** Calls `listener` with every event the daemon pushes, until the function it returns is called. */
  onEvent: (listener: (event: SubscriptionEvent) => void) => () => void;
}

const RealtimeContext = createContext<RealtimeContextValue | null>(null);

type RunPage = MethodResult<"run.list">;

function upsertRunInList(
  old: RunPage,
  run: RunView,
  includeAll: boolean,
  projectFilter?: string | null,
): RunPage {
  const idx = old.items.findIndex((item) => item.id === run.id);
  const held = old.items[idx];
  if (held && isOlder(run, held)) return old;
  const matchesProject = !projectFilter || (run.project ?? "default") === projectFilter;
  const isActive = isLive(run.status) || run.status === "stopped";
  if (!matchesProject || (!includeAll && !isActive)) {
    return dropRunFromList(old, run.id);
  }
  if (idx === -1) {
    return {
      ...old,
      items: [run, ...old.items],
    };
  }
  const nextItems = [...old.items];
  nextItems[idx] = run;
  return {
    ...old,
    items: nextItems,
  };
}

function dropRunFromList(old: RunPage, id: string): RunPage {
  if (!old.items.some((item) => item.id === id)) return old;
  return { ...old, items: old.items.filter((item) => item.id !== id) };
}

function mergeProjectQueueIntoGlobal(
  prev: MergeQueueStatusView | undefined,
  projectId: string,
  incoming: MergeQueueStatusView,
): MergeQueueStatusView | undefined {
  if (!prev) {
    return prev;
  }
  const preserved = prev.items.filter((item) => item.project_id !== projectId);
  return {
    ...prev,
    items: [...preserved, ...incoming.items],
  };
}

function invalidateAllRealtimeCaches(
  queryClient: ReturnType<typeof useQueryClient>,
  includeInitialize: boolean,
): void {
  if (includeInitialize) {
    void queryClient.invalidateQueries({ queryKey: queryKeys.initialize });
  }
  void queryClient.invalidateQueries({ queryKey: queryKeys.daemonStatus });
  void queryClient.invalidateQueries({ queryKey: ["runs"] });
  void queryClient.invalidateQueries({ queryKey: ["run"] });
  void queryClient.invalidateQueries({ queryKey: ["runEvents"] });
  void queryClient.invalidateQueries({ queryKey: ["runReceipt"] });
  void queryClient.invalidateQueries({ queryKey: ["runVerify"] });
  void queryClient.invalidateQueries({ queryKey: ["runPlan"] });
  void queryClient.invalidateQueries({ queryKey: ["runChanges"] });
  void queryClient.invalidateQueries({ queryKey: ["decision"] });
  void queryClient.invalidateQueries({ queryKey: ["workflowGraph"] });
  void queryClient.invalidateQueries({ queryKey: ["workflowSource"] });
  void queryClient.invalidateQueries({ queryKey: ["preflight"] });
  void queryClient.invalidateQueries({ queryKey: ["workflows"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.projects });
  void queryClient.invalidateQueries({ queryKey: queryKeys.organizations });
  void queryClient.invalidateQueries({ queryKey: queryKeys.teams });
  void queryClient.invalidateQueries({ queryKey: queryKeys.workspaces });
  void queryClient.invalidateQueries({ queryKey: queryKeys.workspaceEnabled });
  void queryClient.invalidateQueries({ queryKey: ["workspaceWorkflows"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.workItems });
  void queryClient.invalidateQueries({ queryKey: ["workItemDetail"] });
  void queryClient.invalidateQueries({ queryKey: ["mergeQueue"] });
  void queryClient.invalidateQueries({ queryKey: ["mergeQueueVerify"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.initiatives });
  void queryClient.invalidateQueries({ queryKey: ["initiative"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.policyStatus });
  void queryClient.invalidateQueries({ queryKey: queryKeys.pullRequestDelivery });
  void queryClient.invalidateQueries({ queryKey: ["adoptionStatus"] });
  void queryClient.invalidateQueries({ queryKey: ["metricsSummary"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.metricsFlaky });
  void queryClient.invalidateQueries({ queryKey: ["packs"] });
  void queryClient.invalidateQueries({ queryKey: ["config"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.providers });
  void queryClient.invalidateQueries({ queryKey: ["providerPrices"] });
  void queryClient.invalidateQueries({ queryKey: ["providerQuotas"] });
  void queryClient.invalidateQueries({ queryKey: ["workflowUsage"] });
  void queryClient.invalidateQueries({ queryKey: queryKeys.knowledgeSources });
  void queryClient.invalidateQueries({ queryKey: ["knowledgeSearch"] });
  void queryClient.invalidateQueries({ queryKey: ["knowledgeDoc"] });
}

export function RealtimeProvider({
  children,
  wsFactory,
}: {
  children: React.ReactNode;
  wsFactory?: (url: string) => WebSocket;
}) {
  const queryClient = useQueryClient();
  const online = useSyncExternalStore(onlineManager.subscribe, () => onlineManager.isOnline());
  const [connectionState, setConnectionState] = useState<WsConnectionState>("disconnected");
  const [authError, setAuthError] = useState<YuntaRpcError | null>(null);
  const [wsError, setWsError] = useState<YuntaRpcError | null>(null);
  const [wsEnabled, setWsEnabled] = useState(false);

  // Gate WebSocket startup on an authenticated `initialize` handshake so
  // unauthenticated browsers never fire a doomed `/ws` upgrade attempt.
  const initState = useQuery({
    queryKey: queryKeys.initialize,
    queryFn: () => yuntaClient.initialize(),
    staleTime: 60_000,
    retry: (count, err) => !isUnauthenticatedError(err) && count < 1,
  });

  useEffect(() => {
    setWsEnabled(Boolean(initState.data) && !authError);
  }, [initState.data, authError]);

  const [listeners] = useState(() => new Set<(event: SubscriptionEvent) => void>());
  const onEvent = useCallback(
    (listener: (event: SubscriptionEvent) => void) => {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    [listeners],
  );

  const handleEvent = useCallback(
    (event: SubscriptionEvent, revisionGap: boolean) => {
      for (const listener of listeners) listener(event);
      switch (event.kind) {
        case "run_changed": {
          const { run_id, snapshot } = event.change;
          runIsTold(run_id, snapshot);
          const prior = queryClient.getQueryData<RunView>(queryKeys.run(run_id));
          if (prior && isOlder(snapshot, prior)) break;
          queryClient.setQueryData(queryKeys.run(run_id), snapshot);
          for (const query of queryClient.getQueryCache().findAll({ queryKey: ["runs"] })) {
            const keyParams = query.queryKey[1] as
              | { all?: boolean; project?: string | null }
              | undefined;
            const includeAll = Boolean(keyParams?.all);
            const projectFilter = keyParams?.project ?? null;
            const old = query.state.data as RunPage | undefined;
            const next = old && upsertRunInList(old, snapshot, includeAll, projectFilter);
            // Skip no-op cache writes so unrelated project queries retain pending invalidations.
            if (next !== old) {
              queryClient.setQueryData(query.queryKey, next);
            }
          }
          void queryClient.invalidateQueries({ queryKey: queryKeys.runEvents(run_id) });
          void queryClient.invalidateQueries({ queryKey: queryKeys.runReceipt(run_id) });
          void queryClient.invalidateQueries({ queryKey: queryKeys.runVerify(run_id) });
          void queryClient.invalidateQueries({ queryKey: ["metricsSummary"] });
          void queryClient.invalidateQueries({ queryKey: queryKeys.metricsFlaky });
          void queryClient.invalidateQueries({ queryKey: queryKeys.daemonStatus });
          void queryClient.invalidateQueries({ queryKey: ["packs"] });
          void queryClient.invalidateQueries({ queryKey: ["config"] });
          if (snapshot.decisions.some((d) => d.open && d.can_resolve == null)) {
            void queryClient.invalidateQueries({ queryKey: ["runs"] });
            void queryClient.invalidateQueries({ queryKey: queryKeys.run(run_id) });
          }
          if (revisionGap) {
            void queryClient.invalidateQueries({ queryKey: queryKeys.run(run_id) });
            void queryClient.invalidateQueries({ queryKey: ["decision", run_id] });
          }
          break;
        }
        case "decisions_changed": {
          void queryClient.invalidateQueries({ queryKey: ["runs"] });
          void queryClient.invalidateQueries({ queryKey: queryKeys.run(event.run_id) });
          void queryClient.invalidateQueries({ queryKey: ["decision", event.run_id] });
          void queryClient.invalidateQueries({ queryKey: queryKeys.daemonStatus });
          break;
        }
        case "merge_queue_changed": {
          const scopedProject = event.project_id?.trim() || null;
          if (scopedProject) {
            queryClient.setQueryData(queryKeys.mergeQueue(scopedProject), event.status);
            queryClient.setQueryData<MergeQueueStatusView>(
              queryKeys.mergeQueue(undefined),
              (prev) => mergeProjectQueueIntoGlobal(prev, scopedProject, event.status),
            );
          } else {
            queryClient.setQueryData(queryKeys.mergeQueue(undefined), event.status);
          }
          void queryClient.invalidateQueries({ queryKey: ["mergeQueue"] });
          break;
        }
        case "initiatives_changed": {
          void queryClient.invalidateQueries({ queryKey: queryKeys.initiatives });
          void queryClient.invalidateQueries({
            queryKey: queryKeys.initiative(event.initiative_id),
          });
          break;
        }
        case "run_deleted": {
          runIsTold(event.run_id, null);
          for (const query of queryClient.getQueryCache().findAll({ queryKey: ["runs"] })) {
            const old = query.state.data as RunPage | undefined;
            const next = old && dropRunFromList(old, event.run_id);
            if (next !== old) {
              queryClient.setQueryData(query.queryKey, next);
            }
          }
          // Evict inactive run caches and force any mounted run/decision observers to reconcile.
          queryClient.removeQueries({ queryKey: queryKeys.run(event.run_id), type: "inactive" });
          queryClient.removeQueries({ queryKey: queryKeys.runEvents(event.run_id) });
          queryClient.removeQueries({ queryKey: queryKeys.runReceipt(event.run_id) });
          queryClient.removeQueries({ queryKey: queryKeys.runVerify(event.run_id) });
          queryClient.removeQueries({ queryKey: ["runPlan", event.run_id] });
          queryClient.removeQueries({ queryKey: ["runChanges", event.run_id] });
          queryClient.removeQueries({ queryKey: ["decision", event.run_id], type: "inactive" });
          void queryClient.invalidateQueries({
            queryKey: queryKeys.run(event.run_id),
            refetchType: "active",
          });
          void queryClient.invalidateQueries({
            queryKey: ["decision", event.run_id],
            refetchType: "active",
          });
          void queryClient.invalidateQueries({ queryKey: ["runs"] });
          void queryClient.invalidateQueries({ queryKey: ["metricsSummary"] });
          void queryClient.invalidateQueries({ queryKey: queryKeys.metricsFlaky });
          void queryClient.invalidateQueries({ queryKey: ["mergeQueue"] });
          void queryClient.invalidateQueries({ queryKey: ["workflowGraph"] });
          void queryClient.invalidateQueries({ queryKey: queryKeys.daemonStatus });
          break;
        }
        case "resync_required": {
          invalidateAllRealtimeCaches(queryClient, false);
          break;
        }
      }
    },
    [queryClient, listeners],
  );

  // Keep one persistent YuntaWsStream so child components registering per-run
  // or voice topics before `initialize` finishes are never dropped.
  const handleEventRef = useRef(handleEvent);
  handleEventRef.current = handleEvent;
  const streamRef = useRef<YuntaWsStream | null>(null);
  if (!streamRef.current) {
    streamRef.current = new YuntaWsStream(
      {
        onEvent: (event, gap) => handleEventRef.current(event, gap),
        onStateChange: (next) => {
          setConnectionState(next);
          if (next === "connected") {
            setWsError(null);
          }
          if (next === "unauthenticated") {
            void queryClient.invalidateQueries({ queryKey: queryKeys.initialize });
          }
        },
        onInitializeError: (err) => {
          setWsError(err);
        },
        onReconnected: () => {
          invalidateAllRealtimeCaches(queryClient, true);
        },
        onAuthProbeNeeded: () => {
          void queryClient.invalidateQueries({ queryKey: queryKeys.initialize });
        },
      },
      wsFactory ? { wsFactory } : undefined,
    );
  }

  useEffect(() => {
    const stream = streamRef.current;
    if (!stream) return;
    const unsubRuns = stream.subscribeTopic("runs");
    const unsubDecisions = stream.subscribeTopic("decisions");
    const unsubQueue = stream.subscribeTopic("merge_queue");
    const unsubInit = stream.subscribeTopic("initiatives");
    return () => {
      unsubRuns();
      unsubDecisions();
      unsubQueue();
      unsubInit();
      stream.stop();
    };
  }, []);

  useEffect(() => {
    const unsubAuth = yuntaClient.onAuthError((err) => {
      setAuthError(err);
      streamRef.current?.stop();
    });
    return unsubAuth;
  }, []);

  useEffect(() => {
    const stream = streamRef.current;
    if (!stream) {
      return;
    }
    if (!wsEnabled || authError) {
      stream.stop();
      return;
    }
    stream.start();
  }, [wsEnabled, authError]);

  const subscribeTopic = useCallback((topic: string, sinceRevision?: number) => {
    const stream = streamRef.current;
    if (!stream) {
      return () => {};
    }
    return stream.subscribeTopic(topic, sinceRevision);
  }, []);

  const clearAuthError = useCallback(() => {
    setAuthError(null);
    setWsError(null);
    void queryClient.invalidateQueries();
  }, [queryClient]);

  const reconnectRealtime = useCallback(() => {
    setWsError(null);
    const stream = streamRef.current;
    if (!stream || !wsEnabled || authError) {
      return;
    }
    stream.stop();
    stream.start();
  }, [wsEnabled, authError]);

  return (
    <RealtimeContext.Provider
      value={{
        connectionState: online ? connectionState : "disconnected",
        authError,
        wsError,
        clearAuthError,
        reconnectRealtime,
        subscribeTopic,
        onEvent,
      }}
    >
      {children}
    </RealtimeContext.Provider>
  );
}

export function useRealtime(): RealtimeContextValue {
  const ctx = useContext(RealtimeContext);
  if (!ctx) {
    throw new Error("useRealtime must be used inside RealtimeProvider");
  }
  return ctx;
}

export function useOptionalRealtimeConnectionState(): WsConnectionState {
  const ctx = useContext(RealtimeContext);
  return ctx?.connectionState ?? "disconnected";
}

function useOptionalAuthError(): YuntaRpcError | null {
  const ctx = useContext(RealtimeContext);
  return ctx?.authError ?? null;
}

export function useMaintenanceState(enabled = true) {
  const authError = useOptionalAuthError();
  const initQuery = useInitialize(enabled);
  const authenticated = enabled && initQuery.isSuccess && !authError;
  const daemonStatusQuery = useDaemonStatus(authenticated, false);
  const maintenanceReason =
    daemonStatusQuery.data !== undefined
      ? (daemonStatusQuery.data.maintenance_reason ?? null)
      : (initQuery.data?.maintenance_reason ?? null);
  return {
    initQuery,
    daemonStatusQuery,
    authenticated,
    maintenanceReason,
    workspaceReady: authenticated && !maintenanceReason,
  };
}

export function useInitialize(enabled = true) {
  return useQuery({
    queryKey: queryKeys.initialize,
    queryFn: () => yuntaClient.initialize(),
    enabled,
    staleTime: 60_000,
    retry: (count, err) => !isUnauthenticatedError(err) && count < 1,
  });
}

export function useRuns(
  all = false,
  enabled = true,
  project?: string | null,
  workspace?: string | null,
) {
  return useQuery({
    queryKey: queryKeys.runs(all, project),
    queryFn: () =>
      askAboutRuns(
        () => yuntaClient.call("run.list", project ? { all, project } : { all }),
        (page, told) =>
          [...told].reduce(
            (runs, [id, run]) =>
              run ? upsertRunInList(runs, run, all, project) : dropRunFromList(runs, id),
            page,
          ),
      ),
    refetchOnReconnect: "always",
    select: (page) =>
      workspace
        ? { ...page, items: page.items.filter((run) => run.target?.workspace === workspace) }
        : page,
    enabled,
    staleTime: 10_000,
  });
}

export function useRun(runId: string, enabled = true) {
  return useQuery({
    queryKey: queryKeys.run(runId),
    queryFn: () =>
      askAboutRuns(
        () => yuntaClient.call("run.get", { run_id: runId }),
        (run, told) => {
          const since = told.get(runId);
          if (since === null) {
            throw new YuntaRpcError({ code: "not_found", problem: `Run ${runId} was deleted.` });
          }
          // What is told at the same revision says that the run's pull request moved.
          return since && !isOlder(since, run) ? since : run;
        },
      ),
    enabled: enabled && runId.length > 0,
    staleTime: 5_000,
    // Active counters can advance without a durable event or a new revision.
    refetchInterval: ({ state }) =>
      state.data?.sessions.some((s) => s.active && s.accounting) ? 5_000 : false,
  });
}

export function useRunEvents(runId: string, enabled = true) {
  return useQuery({
    queryKey: queryKeys.runEvents(runId),
    queryFn: () => yuntaClient.call("run.events", { run_id: runId }),
    enabled: enabled && runId.length > 0,
    staleTime: 5_000,
  });
}

/**
 * A plan the run holds, by its digest, with what stands beside its card. The document never changes
 * under it, and what is told of it does as the run goes on: `told` is another number each time its
 * card says something else, which reads it again. No `document` reads nothing.
 */
export function useRunPlan(runId: string, document: string | null, told: number) {
  return useQuery({
    queryKey: queryKeys.runPlan(runId, document, told),
    queryFn: () => yuntaClient.call("run.plan", { run_id: runId, document: document ?? "" }),
    enabled: document !== null,
    staleTime: 5_000,
    // What was read of another plan says nothing of this one.
    placeholderData: (before, query) => (query?.queryKey[2] === document ? before : undefined),
  });
}

/** What the run changed in `path` up to its commit `head`. */
export function useRunChanges(runId: string, path: string, head: string) {
  return useQuery({
    queryKey: queryKeys.runChanges(runId, path, head),
    queryFn: () => yuntaClient.call("run.changes", { run_id: runId, path }),
    staleTime: 5_000,
    placeholderData: keepPreviousData,
  });
}

export function useRunReceipt(runId: string, enabled = true) {
  return useQuery({
    queryKey: queryKeys.runReceipt(runId),
    queryFn: () => yuntaClient.call("run.receipt", { run_id: runId }),
    enabled: enabled && runId.length > 0,
    retry: false,
  });
}

export function useRunVerify(runId: string, enabled = true) {
  return useQuery({
    queryKey: queryKeys.runVerify(runId),
    queryFn: () => yuntaClient.call("run.verify", { run_id: runId }),
    enabled: enabled && runId.length > 0,
    retry: false,
  });
}

export function useDecision(params: DecisionGetParams, enabled = true) {
  return useQuery({
    queryKey: queryKeys.decision(params.run_id, params.decision_id),
    queryFn: () => yuntaClient.call("decision.get", params),
    enabled: enabled && params.run_id.length > 0 && params.decision_id.length > 0,
    staleTime: 5_000,
    // The daemon words an open decision from the configuration as it stands when it is read, and
    // no event says that a person edited a file, so an open decision is read again on focus.
    refetchOnWindowFocus: (query) => (query.state.data?.open ? "always" : false),
  });
}

/** What granting an amount of a limit would do, before anybody signs it. */
export function useGrantPreview(params: RunGrantPreviewParams, enabled = true) {
  return useQuery({
    queryKey: queryKeys.grantPreview(params),
    queryFn: () => yuntaClient.call("run.grant_preview", params),
    enabled,
    // A run that works uses more by the second, so what a grant leaves is never kept.
    gcTime: 0,
    retry: false,
  });
}

/**
 * Makes the browser window gaining focus count as regaining focus for the queries that read
 * again on it, beside the tab turning visible: a person who edits a file in another window and
 * comes back to a tab that stayed visible fires no `visibilitychange`.
 */
export function watchWindowFocus(): void {
  focusManager.setEventListener((onFocus) => {
    const listener = () => onFocus();
    window.addEventListener("visibilitychange", listener);
    window.addEventListener("focus", listener);
    return () => {
      window.removeEventListener("visibilitychange", listener);
      window.removeEventListener("focus", listener);
    };
  });
}

export function useWorkflows(enabled = true, project?: string | null) {
  return useQuery({
    queryKey: queryKeys.workflowsFor(project),
    queryFn: () => yuntaClient.call("workflow.list", project ? { project } : {}),
    enabled,
    staleTime: 30_000,
  });
}

/** What the last runs of a workflow used, and the last sessions of each of its steps. */
export function useWorkflowUsage(workflow: string, project?: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.workflowUsage(workflow, project),
    queryFn: () =>
      yuntaClient.call("workflow.usage", { workflow, ...(project ? { project } : {}) }),
    enabled: enabled && workflow.length > 0,
    staleTime: 30_000,
  });
}

export function useWorkflowGraph(
  workflow: string | null,
  runId: string | null,
  enabled = true,
  project?: string | null,
) {
  return useQuery({
    queryKey: queryKeys.workflowGraph(workflow, runId, project),
    queryFn: () =>
      yuntaClient.call("workflow.graph", {
        workflow,
        run_id: runId,
        ...(project ? { project } : {}),
      }),
    enabled: enabled && Boolean(workflow || runId),
    staleTime: 10_000,
  });
}

export function useMergeQueue(projectId?: string, enabled = true) {
  return useQuery({
    queryKey: queryKeys.mergeQueue(projectId),
    queryFn: () =>
      yuntaClient.call("merge_queue.status", projectId ? { project_id: projectId } : {}),
    enabled,
    staleTime: 10_000,
  });
}

export function useMergeQueueVerify(itemId: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.mergeQueueVerify(itemId ?? ""),
    queryFn: () => yuntaClient.call("merge_queue.verify", { item_id: itemId ?? "" }),
    enabled: enabled && Boolean(itemId),
  });
}

export function useInitiatives(enabled = true) {
  return useQuery({
    queryKey: queryKeys.initiatives,
    queryFn: () => yuntaClient.call("initiative.list", {}),
    enabled,
    staleTime: 10_000,
  });
}

export function useInitiative(id: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.initiative(id ?? ""),
    queryFn: () => yuntaClient.call("initiative.get", { id: id ?? "" }),
    enabled: enabled && Boolean(id),
    staleTime: 5_000,
    retry: false,
  });
}

export function usePacks(global = false, enabled = true, project?: string | null) {
  const effectiveProject = global ? null : (project ?? null);
  return useQuery({
    queryKey: queryKeys.packs(global, effectiveProject),
    queryFn: () =>
      yuntaClient.call(
        "pack.list",
        effectiveProject ? { global, project: effectiveProject } : { global },
      ),
    enabled,
    staleTime: 30_000,
  });
}

export function useProviders(enabled = true) {
  return useQuery({
    queryKey: queryKeys.providers,
    queryFn: () => yuntaClient.call("provider.status", {}),
    enabled,
    staleTime: 30_000,
  });
}

/**
 * A list the daemon keeps of its providers: what it has at once, and then what it reads again
 * because that one was old. It asks each time a screen that shows it comes up.
 */
function useKeptList<T>(key: readonly unknown[], ask: (refresh: Refresh) => Promise<T>) {
  const kept = useQuery({
    queryKey: [...key, "kept"],
    queryFn: () => ask("never"),
    staleTime: Number.POSITIVE_INFINITY,
  });
  const read = useQuery({
    queryKey: [...key, "read"],
    queryFn: () => ask("when_old"),
    refetchOnMount: "always",
  });
  const data = read.data ?? kept.data;
  return { data, error: data ? null : read.error, isLoading: !data && read.isLoading };
}

/** The dollars each model costs here, and where each price comes from. */
export function useProviderPrices(project?: string | null) {
  return useKeptList(queryKeys.prices(project), (refresh) =>
    yuntaClient.call("provider.prices", { ...(project ? { project } : {}), refresh }),
  );
}

/** Downloads the published prices again, for a person who asked for it. */
export function useUpdatePricesMutation(project?: string | null) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: () =>
      yuntaClient.call("provider.prices", { ...(project ? { project } : {}), refresh: "now" }),
    onSuccess: (prices) =>
      qc.setQueryData<ProviderPricesView>([...queryKeys.prices(project), "read"], prices),
  });
}

/** How much of the plan of each account is used. */
export function useProviderQuotas(project?: string | null) {
  return useKeptList(queryKeys.quotas(project), (refresh) =>
    yuntaClient.call("provider.quotas", { ...(project ? { project } : {}), refresh }),
  );
}

/** Proves how one provider would launch on the daemon's machine; sends a turn only when asked. */
export function useProviderProbeMutation() {
  return useMutation({
    mutationFn: (params: ProviderProbeParams) => yuntaClient.call("provider.probe", params),
  });
}

export function useDaemonStatus(enabled = true, pollMaintenance = true) {
  return useQuery({
    queryKey: queryKeys.daemonStatus,
    queryFn: () => yuntaClient.call("daemon.status", {}),
    enabled,
    staleTime: 10_000,
    refetchInterval: pollMaintenance
      ? (query) => (query.state.data?.maintenance_reason ? 5_000 : false)
      : false,
  });
}

export function usePolicyStatus(enabled = true) {
  return useQuery({
    queryKey: queryKeys.policyStatus,
    queryFn: () => yuntaClient.call("policy.status", {}),
    enabled,
    staleTime: 30_000,
  });
}

export function useConfig(scope?: "project" | "person", enabled = true, project?: string | null) {
  const effectiveProject = scope === "person" ? null : (project ?? null);
  return useQuery({
    queryKey: queryKeys.config(scope, effectiveProject),
    queryFn: () =>
      yuntaClient.call("config.get", {
        ...(scope ? { scope } : {}),
        ...(effectiveProject ? { project: effectiveProject } : {}),
      }),
    enabled,
    staleTime: 30_000,
  });
}

/**
 * The ways a step can go outside its plan, in the words of the settings of `project`. The form is of
 * a file that says nothing, so none of them is what the project picked.
 */
export function useOutsidePlanWays(project: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.outsidePlanWays(project),
    queryFn: async () => {
      const { fields } = await yuntaClient.call("config.edit", {
        scope: "project",
        source: "",
        ...(project ? { project } : {}),
      });
      return fields?.find(({ leeway }) => leeway)?.leeway ?? null;
    },
    enabled,
    staleTime: Number.POSITIVE_INFINITY,
  });
}

/**
 * Asks what stops `run` (`readiness` mode), each time a component that shows it mounts, since an
 * answer is never fresh. Not the New run screen's own question, which its draft asks as a person
 * fills the run in.
 */
export function useRunPreflight(run: RunRequest, enabled = true) {
  return useQuery({
    queryKey: queryKeys.preflight(run),
    queryFn: () => yuntaClient.call("run.preflight", { ...run, mode: "readiness" }),
    enabled: enabled && run.workflow.length > 0,
    staleTime: 0,
    retry: false,
  });
}

export function useProjectInitPreview(enabled: boolean, project?: string | null) {
  return useQuery({
    queryKey: queryKeys.projectInitPreviewFor(project),
    queryFn: () =>
      yuntaClient.call("project.init", project ? { dry_run: true, project } : { dry_run: true }),
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

export function useProjectInitMutation() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (params: ProjectInitParams) => yuntaClient.call("project.init", params),
    onSuccess: (_, vars) => {
      if (!vars.dry_run) {
        void qc.invalidateQueries({ queryKey: queryKeys.workflows });
        void qc.invalidateQueries({ queryKey: queryKeys.projects });
        void qc.invalidateQueries({ queryKey: ["packs"] });
        void qc.invalidateQueries({ queryKey: ["config"] });
        void qc.invalidateQueries({ queryKey: queryKeys.projectInitPreview });
        void qc.invalidateQueries({ queryKey: ["preflight"] });
        void qc.invalidateQueries({ queryKey: ["migrationPlan"] });
      }
    },
  });
}

export function useMigrationPlan(domain?: MigrationDomain, enabled = true) {
  return useQuery({
    queryKey: queryKeys.migrationPlan(domain),
    queryFn: () => yuntaClient.call("migration.plan", domain ? { domain } : {}),
    enabled,
    staleTime: 10_000,
    retry: false,
  });
}

export function useMigrationApplyMutation() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (params: MigrationApplyParams) => yuntaClient.call("migration.apply", params),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: queryKeys.initialize });
      void qc.invalidateQueries({ queryKey: queryKeys.daemonStatus });
      void qc.invalidateQueries({ queryKey: ["migrationPlan"] });
      void qc.invalidateQueries({ queryKey: ["config"] });
      void qc.invalidateQueries({ queryKey: ["runs"] });
      void qc.invalidateQueries({ queryKey: ["workflows"] });
      void qc.invalidateQueries({ queryKey: ["workflowSource"] });
      void qc.invalidateQueries({ queryKey: ["preflight"] });
      void qc.invalidateQueries({ queryKey: ["adoptionStatus"] });
    },
  });
}

export function useMetricsSummary(enabled = true, params?: MetricsSummaryParams) {
  return useQuery({
    queryKey: queryKeys.metricsSummaryFor(params),
    queryFn: () => yuntaClient.call("metrics.summary", params ?? {}),
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

export function useMetricsFlaky(enabled = true) {
  return useQuery({
    queryKey: queryKeys.metricsFlaky,
    queryFn: () => yuntaClient.call("metrics.flaky", {}),
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

export function usePullRequestDelivery(project: string) {
  return useQuery({
    queryKey: [...queryKeys.pullRequestDelivery, project],
    queryFn: ({ signal }) => yuntaClient.call("connector.delivery", { project }, { signal }),
    // Account labels and change previews belong to the current manager only.
    gcTime: 0,
    staleTime: 0,
    // Git and the organization owner can both change outside this tab.
    refetchOnWindowFocus: "always",
    retry: false,
  });
}

export function useSetPullRequestDelivery() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (params: MethodParams<"connector.set_delivery">) =>
      yuntaClient.call("connector.set_delivery", params),
    onSuccess: async () => {
      await Promise.all(
        [
          queryKeys.pullRequestDelivery,
          queryKeys.projectSources,
          ["preflight"],
          ["mergeQueue"],
        ].map((queryKey) => qc.invalidateQueries({ queryKey })),
      );
    },
    onError: () => qc.invalidateQueries({ queryKey: queryKeys.pullRequestDelivery }),
  });
}

export function useOrganizations(enabled = true) {
  return useQuery({
    queryKey: queryKeys.organizations,
    queryFn: () => yuntaClient.call("organization.list", {}),
    enabled,
    staleTime: 10_000,
    retry: false,
  });
}

export function useOrganizationMutations() {
  const qc = useQueryClient();
  const invalidate = async () => {
    await Promise.all(
      [
        queryKeys.organizations,
        ["settings"],
        queryKeys.pullRequestDelivery,
        queryKeys.teams,
        queryKeys.workspaces,
        queryKeys.workspaceEnabled,
      ].map((queryKey) => qc.invalidateQueries({ queryKey })),
    );
  };
  return {
    save: useMutation({
      mutationFn: (organization: MethodParams<"organization.save">["organization"]) =>
        yuntaClient.call("organization.save", { organization }),
      onSuccess: invalidate,
      onError: () => void qc.invalidateQueries({ queryKey: queryKeys.organizations }),
    }),
    remove: useMutation({
      mutationFn: (params: MethodParams<"organization.remove">) =>
        yuntaClient.call("organization.remove", params),
      onSuccess: invalidate,
      onError: () => void qc.invalidateQueries({ queryKey: queryKeys.organizations }),
    }),
  };
}

export function useTeams(enabled = true) {
  return useQuery({
    queryKey: queryKeys.teams,
    queryFn: () => yuntaClient.call("team.list", {}),
    enabled,
    staleTime: 10_000,
    retry: false,
  });
}

export function useTeamMutations() {
  const qc = useQueryClient();
  const invalidate = async () => {
    await Promise.all(
      [
        queryKeys.teams,
        queryKeys.organizations,
        queryKeys.workspaces,
        queryKeys.workspaceEnabled,
      ].map((queryKey) => qc.invalidateQueries({ queryKey })),
    );
  };
  return {
    save: useMutation({
      mutationFn: (team: MethodParams<"team.save">["team"]) =>
        yuntaClient.call("team.save", { team }),
      onSuccess: invalidate,
      onError: () => void qc.invalidateQueries({ queryKey: queryKeys.teams }),
    }),
    remove: useMutation({
      mutationFn: (params: MethodParams<"team.remove">) => yuntaClient.call("team.remove", params),
      onSuccess: invalidate,
      onError: () => void qc.invalidateQueries({ queryKey: queryKeys.teams }),
    }),
  };
}

/** The bridges that presented themselves to the server. */
export function useBridges(enabled = true) {
  return useQuery({
    queryKey: queryKeys.bridges,
    queryFn: () => yuntaClient.call("bridge.list", {}),
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

const NO_BRIDGES: readonly KnownBridge[] = [];

/** The bridges the server knows, for the words of a screen. None until it says, or when it fails. */
export function useKnownBridges(): readonly KnownBridge[] {
  return useBridges().data?.items ?? NO_BRIDGES;
}

/** Whose each account is. The server tells only an administrator without a project scope. */
export function useAccountLinks(enabled = true) {
  return useQuery({
    queryKey: queryKeys.accountLinks,
    queryFn: () => yuntaClient.call("identity.list", {}),
    enabled,
    staleTime: 10_000,
    retry: false,
  });
}

export function useAccountLinkMutations() {
  const qc = useQueryClient();
  // Also after a refusal: it says that somebody else linked or unlinked the account meanwhile.
  const onSettled = () => qc.invalidateQueries({ queryKey: queryKeys.accountLinks });
  return {
    link: useMutation({
      mutationFn: (link: AccountLink) => yuntaClient.call("identity.link", link),
      onSettled,
    }),
    unlink: useMutation({
      mutationFn: ({ bridge, account }: AccountLink) =>
        yuntaClient.call("identity.unlink", { bridge, account }),
      onSettled,
    }),
  };
}

export function useWorkspaces(enabled = true) {
  return useQuery({
    queryKey: queryKeys.workspaces,
    queryFn: () => yuntaClient.call("workspace.list", {}),
    enabled,
    staleTime: 10_000,
    refetchInterval: 30_000,
    retry: false,
  });
}

export function useWorkspaceEnabled(enabled = true) {
  return useQuery({
    queryKey: queryKeys.workspaceEnabled,
    queryFn: () => yuntaClient.call("workspace.enabled", {}),
    enabled,
    staleTime: 10_000,
    retry: false,
  });
}

export function useWorkspaceWorkflows(workspace: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.workspaceWorkflows(workspace),
    queryFn: () => yuntaClient.call("workspace.workflows", { workspace: workspace ?? "" }),
    enabled: enabled && Boolean(workspace),
    staleTime: 15_000,
    retry: false,
  });
}

export function runDestination(run: Pick<RunView, "project" | "target">) {
  return {
    activeProject: run.target?.project_id ?? run.project ?? null,
    activeWorkspace: run.target?.workspace ?? null,
  };
}

export function useWorkspaceAccess(
  enabled: boolean,
  {
    workflows,
    run,
  }: {
    workflows?: readonly WorkspaceWorkflowItem[] | undefined;
    run?: Pick<RunView, "project" | "target"> | undefined;
  } = {},
) {
  const selected = useActiveProject();
  const { activeProject, activeWorkspace } = run ? runDestination(run) : selected;
  const initQuery = useInitialize(enabled);
  const catalog = useWorkspaces(enabled && Boolean(activeWorkspace));
  const workspace = catalog.data?.items?.find((item) => item.id === activeWorkspace);
  const needsWorkflowFallback =
    enabled &&
    Boolean(activeWorkspace) &&
    workflows === undefined &&
    Boolean(workspace) &&
    workspace?.project_access == null;
  const workflowsQuery = useWorkspaceWorkflows(activeWorkspace, needsWorkflowFallback);

  const canManageCatalog = Boolean(catalog.data?.can_manage && !catalog.isError);
  const perms = catalog.isError
    ? { canManage: false, canConfigure: false }
    : resolveWorkspacePermissions(workspace, canManageCatalog);
  const effectiveWorkflows = workflows ?? workflowsQuery.data?.items;
  const accessOptions = {
    actorId: initQuery.data?.actor_id,
    role: initQuery.data?.role,
    workflows: effectiveWorkflows,
    catalogCanManage: canManageCatalog,
  };
  const projectAccess = (project: string | null | undefined) =>
    catalog.isError ? null : resolveProjectAccess(workspace, project, accessOptions).access;
  const canRunProject = (project: string | null | undefined) =>
    !catalog.isError && resolveProjectAccess(workspace, project, accessOptions).canRun;
  const readableProjects = catalog.isError
    ? []
    : (workspace?.projects.filter((project) => projectAccess(project) !== null) ?? []);
  const runnableProjects = catalog.isError
    ? []
    : (workspace?.projects.filter((project) => canRunProject(project)) ?? []);
  const activeProjectAccess = projectAccess(activeProject);
  return {
    activeProject,
    activeWorkspace,
    init: initQuery,
    role: initQuery.data?.role,
    isLoading:
      initQuery.isLoading ||
      catalog.isLoading ||
      (needsWorkflowFallback && workflowsQuery.isLoading),
    catalog,
    workspace,
    canManageCatalog,
    canManageWorkspace: perms.canManage,
    canConfigureWorkspace: perms.canConfigure,
    projectAccess,
    canRunProject,
    readableProjects,
    runnableProjects,
    canApproveActiveProject: activeWorkspace === null || activeProjectAccess === "approve",
    canStart:
      activeWorkspace === null ||
      (!catalog.isError && Boolean(workspace) && canRunProject(activeProject)),
  };
}

export function useWorkItems(workspace: string | null, enabled = true) {
  return useQuery({
    enabled,
    queryKey: [...queryKeys.workItems, workspace],
    queryFn: () => yuntaClient.call("work.list", workspace ? { workspace } : {}),
    refetchInterval: 5_000,
  });
}

export function useWorkItemDetail(id: string | null, workspace: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.workItemDetail(id ?? "", workspace),
    queryFn: () => yuntaClient.call("work.list", { target: id ?? "" }),
    enabled: enabled && Boolean(id),
    staleTime: 0,
    refetchOnMount: "always",
    retry: false,
  });
}

export function useWorkDiagnose() {
  return useMutation({
    mutationFn: (params: WorkDiagnoseParams) => yuntaClient.call("work.diagnose", params),
  });
}

export function useProjects(enabled = true) {
  return useQuery({
    queryKey: queryKeys.projects,
    queryFn: () => yuntaClient.call("project.list", {}),
    enabled,
    staleTime: 30_000,
  });
}

/**
 * One project whole: its base, its branches and what its checkout has uncommitted. Read again at
 * every visit, since a person commits and switches branches outside the browser.
 */
export function useProject(name?: string | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.project(name),
    queryFn: () => yuntaClient.call("project.get", name ? { name } : {}),
    enabled,
    staleTime: 0,
  });
}

let workflowSourceFetchSeq = 0;
const workflowSourceSettledSeq = new Map<string, { dataSeq: number; errorSeq: number }>();

/** Returns the latest monotonic sequence assigned to any started `workflow.get` fetch. */
export function currentWorkflowSourceFetchSeq(): number {
  return workflowSourceFetchSeq;
}

/** Returns the latest fetch start sequences that settled as data or error for a workflow source key. */
export function getWorkflowSourceSettledSeq(queryKey: readonly unknown[]): {
  dataSeq: number;
  errorSeq: number;
} {
  return workflowSourceSettledSeq.get(JSON.stringify(queryKey)) ?? { dataSeq: 0, errorSeq: 0 };
}

export function useWorkflowSource(name: string, place?: WorkflowPlace | null, enabled = true) {
  const queryKey = queryKeys.workflowSource(name, place);
  const keyId = JSON.stringify(queryKey);
  return useQuery({
    queryKey,
    queryFn: async ({ signal }) => {
      const seq = ++workflowSourceFetchSeq;
      try {
        const result = await yuntaClient.call("workflow.get", place ? { name, place } : { name });
        if (!signal.aborted) {
          const prev = workflowSourceSettledSeq.get(keyId);
          workflowSourceSettledSeq.set(keyId, {
            dataSeq: Math.max(prev?.dataSeq ?? 0, seq),
            errorSeq: prev?.errorSeq ?? 0,
          });
        }
        return result;
      } catch (err) {
        if (!signal.aborted) {
          const prev = workflowSourceSettledSeq.get(keyId);
          workflowSourceSettledSeq.set(keyId, {
            dataSeq: prev?.dataSeq ?? 0,
            errorSeq: Math.max(prev?.errorSeq ?? 0, seq),
          });
        }
        throw err;
      }
    },
    enabled: enabled && name.length > 0,
    // Always fetch authoritative live workflow YAML on mount and route switches so Studio never
    // hydrates stale or deleted revisions across explicit and unqualified routes.
    staleTime: 0,
    refetchOnMount: "always",
  });
}

export function useAdoptionStatus(packRef?: string, enabled = true, projectId?: string | null) {
  return useQuery({
    queryKey: queryKeys.adoptionStatus(packRef, projectId),
    queryFn: () => {
      const params: { pack_ref?: string; project_id?: string } = {};
      if (packRef) {
        params.pack_ref = packRef;
      }
      if (projectId) {
        params.project_id = projectId;
      }
      return yuntaClient.call("adoption.status", params);
    },
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

function knowledgeSourcesFor(projectId?: string | null) {
  return {
    queryKey: [...queryKeys.knowledgeSources, projectId ?? null],
    queryFn: () =>
      yuntaClient.call("knowledge.sources", projectId ? { project_id: projectId } : {}),
    staleTime: 30_000,
  };
}

export function useKnowledgeSources(enabled = true, projectId?: string | null) {
  return useQuery({ ...knowledgeSourcesFor(projectId), enabled });
}

export function useWorkspaceSources(projects: string[]) {
  return useQueries({ queries: projects.map(knowledgeSourcesFor) });
}

export function useKnowledgeSearch(
  query: string,
  sourceId?: string,
  enabled = true,
  projectId?: string | null,
) {
  const trimmed = query.trim();
  return useQuery({
    queryKey: queryKeys.knowledgeSearch(trimmed, sourceId, projectId),
    queryFn: () => {
      const params: KnowledgeSearchParams = {
        query: trimmed,
        limit: 25,
        ...(sourceId ? { source_id: sourceId } : {}),
        ...(projectId ? { project_id: projectId } : {}),
      };
      return yuntaClient.call("knowledge.search", params);
    },
    enabled: enabled && trimmed.length > 0,
    staleTime: 10_000,
  });
}

export function useKnowledgeDoc(params: KnowledgeGetParams | null, enabled = true) {
  return useQuery({
    queryKey: queryKeys.knowledgeDoc(
      params?.source_id ?? "",
      params?.path ?? "",
      params?.start_line ?? undefined,
      params?.max_lines ?? undefined,
      params?.project_id ?? null,
    ),
    queryFn: () => yuntaClient.call("knowledge.get", params ?? { source_id: "", path: "" }),
    enabled: enabled && Boolean(params && params.source_id.length > 0 && params.path.length > 0),
    staleTime: 30_000,
  });
}

export function useLearningProposals(enabled = true) {
  return useQuery({
    queryKey: queryKeys.learningProposals,
    queryFn: () => yuntaClient.call("learning.proposals", {}),
    enabled,
    staleTime: 15_000,
    retry: false,
  });
}

export function useLearningSignals(enabled = true) {
  return useQuery({
    queryKey: queryKeys.learningSignals,
    queryFn: () => yuntaClient.call("learning.signals", { limit: 50 }),
    enabled,
    staleTime: 15_000,
    retry: false,
  });
}

export function useKnowledgeMutations() {
  const qc = useQueryClient();
  return {
    sync: useMutation({
      mutationFn: (params: KnowledgeSyncParams) => yuntaClient.call("knowledge.sync", params),
      onSuccess: () => {
        void qc.invalidateQueries({ queryKey: queryKeys.knowledgeSources });
        void qc.invalidateQueries({ queryKey: ["knowledgeSearch"] });
      },
    }),
    triggerLearning: useMutation({
      mutationFn: (params: LearningTriggerParams) => yuntaClient.call("learning.trigger", params),
      onSuccess: () => {
        void qc.invalidateQueries({ queryKey: queryKeys.learningProposals });
        void qc.invalidateQueries({ queryKey: queryKeys.learningSignals });
      },
    }),
    dismissProposal: useMutation({
      mutationFn: (params: LearningDismissParams) => yuntaClient.call("learning.dismiss", params),
      onSuccess: () => {
        void qc.invalidateQueries({ queryKey: queryKeys.learningProposals });
      },
    }),
  };
}

/** Writes the price a person gives a model in their own configuration, whatever else is there. */
export function useSetPriceMutation() {
  const { saveConfig } = useSettingsMutations();
  return useMutation({
    mutationFn: async ({ model, rate }: { model: string; rate: Partial<Rate> }) => {
      const scope = "person";
      const file = (await yuntaClient.call("config.get", { scope })) as ConfigSourceView;
      const edited = await yuntaClient.call("config.edit", {
        scope,
        source: file.source,
        edits: [{ op: "set", path: ["prices", "models", model], value: rate }],
      });
      return saveConfig.mutateAsync({
        scope,
        source: edited.source,
        expected: file.revision ? { kind: "revision", sha256: file.revision } : { kind: "absent" },
      });
    },
  });
}

export function useSettingsMutations(owner?: SettingsOwner) {
  const qc = useQueryClient();
  return {
    checkConfig: useMutation({
      mutationFn: (params: ConfigCheckParams) => yuntaClient.call("config.check", params),
    }),
    saveConfig: useMutation({
      mutationFn: (params: ConfigSaveParams) => {
        if (!owner) return yuntaClient.call("config.save", params);
        if (params.expected.kind !== "revision") {
          throw new Error("Review the current shared settings before saving.");
        }
        return yuntaClient.call("settings.save", {
          owner,
          source: params.source,
          expected: params.expected.sha256,
        });
      },
      onSuccess: () => {
        if (owner) void qc.invalidateQueries({ queryKey: ["settings"] });
        void qc.invalidateQueries({ queryKey: ["config"] });
        void qc.invalidateQueries({ queryKey: queryKeys.pullRequestDelivery });
        void qc.invalidateQueries({ queryKey: queryKeys.metricsSummary });
        void qc.invalidateQueries({ queryKey: queryKeys.providers });
        void qc.invalidateQueries({ queryKey: ["providerPrices"] });
        void qc.invalidateQueries({ queryKey: ["migrationPlan"] });
        void qc.invalidateQueries({ queryKey: ["preflight"] });
      },
    }),
    savePolicy: useMutation({
      mutationFn: (params: PolicySaveParams) => yuntaClient.call("policy.save", params),
      onSuccess: (view) => {
        qc.setQueryData(queryKeys.policyStatus, view);
        void qc.invalidateQueries({ queryKey: queryKeys.pullRequestDelivery });
        void qc.invalidateQueries({ queryKey: queryKeys.metricsSummary });
      },
    }),
    promoteAdoption: useMutation({
      mutationFn: (params: AdoptionPromoteParams) => yuntaClient.call("adoption.promote", params),
      onSuccess: () => {
        void qc.invalidateQueries({ queryKey: ["adoptionStatus"] });
      },
    }),
    previewWorkspace: useMutation({
      mutationFn: (params: WorkspacePreviewParams) => yuntaClient.call("workspace.preview", params),
    }),
  };
}

export function useWorkflowMutations() {
  const qc = useQueryClient();
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  return {
    checkWorkflow: useMutation({
      mutationFn: (params: WorkflowCheckParams) => yuntaClient.call("workflow.check", params),
    }),
    saveWorkflow: useMutation({
      mutationFn: (params: WorkflowSaveParams) => yuntaClient.call("workflow.save", params),
      onSuccess: (_, vars) => {
        void qc.invalidateQueries({ queryKey: queryKeys.workflows });
        qc.removeQueries({ queryKey: ["workflowSource", vars.name], type: "inactive" });
        void qc.invalidateQueries({ queryKey: queryKeys.workflowSource(vars.name, vars.place) });
        void qc.invalidateQueries({ queryKey: queryKeys.workflowSource(vars.name, null) });
        void qc.invalidateQueries({ queryKey: ["workflowGraph"] });
      },
      onError: (err, vars) => {
        if (extractConflictRevision(err)?.kind !== "absent") {
          return;
        }
        // Runs at the mutation level even after the initiating Studio instance unmounts:
        // remove all inactive caches for this workflow, reset active observers if the initiating
        // instance unmounted, or mark active observers stale without refetching while mounted.
        const workflowPrefix = ["workflowSource", vars.name] as const;
        qc.removeQueries({ queryKey: workflowPrefix, type: "inactive" });
        if (!mountedRef.current) {
          void qc.resetQueries({ queryKey: workflowPrefix, type: "active" });
        } else {
          void qc.invalidateQueries({
            queryKey: workflowPrefix,
            type: "active",
            refetchType: "none",
          });
        }
      },
    }),
  };
}

export function useRunMutations() {
  const qc = useQueryClient();
  const invalidateRuns = (runId?: string) => {
    void qc.invalidateQueries({ queryKey: ["runs"] });
    if (runId) {
      void qc.invalidateQueries({ queryKey: queryKeys.run(runId) });
      void qc.invalidateQueries({ queryKey: queryKeys.runEvents(runId) });
      void qc.invalidateQueries({ queryKey: ["decision", runId] });
    }
  };

  return {
    stopRun: useMutation({
      mutationFn: (params: RunIdParams) => yuntaClient.call("run.stop", params),
      onSuccess: (run) => invalidateRuns(run.id),
    }),
    resumeRun: useMutation({
      // The answer comes once the resume is recorded, so its warnings show while the run goes on.
      mutationFn: (params: RunResumeParams) =>
        yuntaClient.call("run.resume", { ...params, return_after_commit: true }),
      onSuccess: ({ run }) => invalidateRuns(run.id),
    }),
    grantRun: useMutation({
      mutationFn: (params: RunGrantParams) => yuntaClient.call("run.grant", params),
      onSuccess: (granted) => invalidateRuns(granted.run.id),
    }),
    syncRun: useMutation({
      mutationFn: (runId: string) =>
        yuntaClient.call("run.sync", { run_id: runId, return_after_commit: true }),
      onSuccess: (run) => invalidateRuns(run.id),
    }),
    closeRun: useMutation({
      mutationFn: (params: RunIdParams) => yuntaClient.call("run.close", params),
      onSuccess: (run) => invalidateRuns(run.id),
    }),
    deleteRun: useMutation({
      mutationFn: (params: RunDeleteParams) => yuntaClient.call("run.delete", params),
      onSuccess: (_, vars) => invalidateRuns(vars.run_id),
    }),
    pruneRuns: useMutation({
      mutationFn: (params: RunPruneParams) => yuntaClient.call("run.prune", params),
      onSuccess: (_, vars) => {
        if (!vars.dry_run) {
          invalidateRuns();
        }
      },
    }),
  };
}

export function useMergeQueueMutations() {
  const qc = useQueryClient();
  const invalidate = () => void qc.invalidateQueries({ queryKey: ["mergeQueue"] });
  return {
    enqueue: useMutation({
      mutationFn: (params: MergeQueueEnqueueParams) =>
        yuntaClient.call("merge_queue.enqueue", params),
      onSuccess: invalidate,
    }),
    pauseItem: useMutation({
      mutationFn: (params: MergeQueueItemIdParams) => yuntaClient.call("merge_queue.pause", params),
      onSuccess: invalidate,
    }),
    resumeItem: useMutation({
      mutationFn: (params: MergeQueueItemIdParams) =>
        yuntaClient.call("merge_queue.resume", params),
      onSuccess: invalidate,
    }),
    evictItem: useMutation({
      mutationFn: (params: MergeQueueEvictParams) => yuntaClient.call("merge_queue.evict", params),
      onSuccess: invalidate,
    }),
  };
}

export function useInitiativeMutations() {
  const { activeWorkspace } = useActiveProject();
  const qc = useQueryClient();
  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: queryKeys.initiatives });
    void qc.invalidateQueries({ queryKey: ["initiative"] });
    void qc.invalidateQueries({ queryKey: queryKeys.workItems });
    void qc.invalidateQueries({ queryKey: ["workItemDetail"] });
  };
  return {
    check: useMutation({
      mutationFn: (params: InitiativeDefineParams) => yuntaClient.call("initiative.check", params),
    }),
    define: useMutation({
      mutationFn: (params: InitiativeDefineParams) => yuntaClient.call("initiative.define", params),
      onSuccess: invalidate,
    }),
    start: useMutation({
      mutationFn: ({ workspace = activeWorkspace, ...start }: InitiativeStartParams) =>
        yuntaClient.call("initiative.start", { ...start, ...(workspace ? { workspace } : {}) }),
      onSuccess: invalidate,
    }),
    pause: useMutation({
      mutationFn: (id: string) => yuntaClient.call("initiative.pause", { id }),
      onSuccess: invalidate,
    }),
    resume: useMutation({
      mutationFn: (id: string) => yuntaClient.call("initiative.resume", { id }),
      onSuccess: invalidate,
    }),
    abort: useMutation({
      mutationFn: (id: string) => yuntaClient.call("initiative.abort", { id }),
      onSuccess: invalidate,
    }),
  };
}

export function useAdminMutations() {
  const qc = useQueryClient();
  const invalidatePacksAndWorkflows = () => {
    void qc.invalidateQueries({ queryKey: ["packs"] });
    void qc.invalidateQueries({ queryKey: queryKeys.workflows });
    void qc.invalidateQueries({ queryKey: ["workflowSource"] });
    void qc.invalidateQueries({ queryKey: ["workflowGraph"] });
    void qc.invalidateQueries({ queryKey: ["preflight"] });
  };
  return {
    auditPack: useMutation({
      mutationFn: (params: PackParams) => yuntaClient.call("pack.audit", params),
    }),
    addPack: useMutation({
      mutationFn: (params: PackParams) => yuntaClient.call("pack.add", params),
      onSuccess: invalidatePacksAndWorkflows,
    }),
    updatePack: useMutation({
      mutationFn: (params: PackParams) => yuntaClient.call("pack.update", params),
      onSuccess: invalidatePacksAndWorkflows,
    }),
    removePack: useMutation({
      mutationFn: (params: PackParams) => yuntaClient.call("pack.remove", params),
      onSuccess: invalidatePacksAndWorkflows,
    }),
    diagnose: useMutation({
      mutationFn: (runId?: string) =>
        yuntaClient.call("daemon.diagnose", runId ? { run_id: runId } : {}),
    }),
    restartDaemon: useMutation({
      mutationFn: () => yuntaClient.call("daemon.restart", {}),
    }),
    stopDaemon: useMutation({
      mutationFn: () => yuntaClient.call("daemon.stop", {}),
    }),
  };
}
