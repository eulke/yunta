import {
  createRootRoute,
  createRoute,
  createRouter,
  type ErrorComponentProps,
  Link,
  Outlet,
  redirect,
  useRouter,
} from "@tanstack/react-router";
import { lazy, Suspense, useEffect, useState } from "react";
import { AppShell } from "../components/AppShell";
import {
  EmptyState,
  ErrorFallback,
  isChunkLoadError,
  LoadingSkeleton,
  tryChunkReloadRecovery,
} from "../components/StateNotice";
import type { EditorSearchParams } from "../features/editor/WorkflowStudioPage";
import type { WorkflowCatalogSearch } from "../features/editor/WorkflowsListPage";
import type { HealthSearchParams } from "../features/health/HealthPage";
import { InboxPage } from "../features/inbox/InboxPage";
import type { KnowledgeSearchParams, KnowledgeTab } from "../features/knowledge/KnowledgePage";
import type { NewRunSearch } from "../features/new-run/NewRunPage";
import { type EvidenceSearch, RECORD_SECTIONS } from "../features/runs/evidence/evidence";
import { RunPage } from "../features/runs/runPage";
import type { SettingsSearchParams } from "../features/settings/SettingsPage";
import { settingsScope } from "../features/settings/sections";
import type { RunStatusFilter, WorkSearchParams, WorkTab } from "../features/work/WorkPage";
import type { WorkspaceSearchParams, WorkspaceTab } from "../features/workspace/WorkspacePage";

// Route-level code splitting keeps the initial /inbox bundle lean (<= 250 KiB gz)
// and defers @shikijs/core, echarts, @xyflow/react, CodeMirror, and domain-wasm
// until their respective routes are opened.
const LazyWorkPage = lazy(async () => {
  const mod = await import("../features/work/WorkPage");
  return { default: mod.WorkPage };
});

const LazyNewRunPage = lazy(async () => {
  const mod = await import("../features/new-run/NewRunPage");
  return { default: mod.NewRunPage };
});

const LazyHealthPage = lazy(async () => {
  const mod = await import("../features/health/HealthPage");
  return { default: mod.HealthPage };
});

const LazyKnowledgePage = lazy(async () => {
  const mod = await import("../features/knowledge/KnowledgePage");
  return { default: mod.KnowledgePage };
});

const LazyWorkflowsListPage = lazy(async () => {
  const mod = await import("../features/editor/WorkflowsListPage");
  return { default: mod.WorkflowsListPage };
});

const LazyWorkflowStudioPage = lazy(async () => {
  const mod = await import("../features/editor/WorkflowStudioPage");
  return { default: mod.WorkflowStudioPage };
});

const LazySettingsPage = lazy(async () => {
  const mod = await import("../features/settings/SettingsPage");
  return { default: mod.SettingsPage };
});

const LazyPacksPage = lazy(async () => {
  const mod = await import("../features/admin/PacksPage");
  return { default: mod.PacksPage };
});

const LazyProvidersPage = lazy(async () => {
  const mod = await import("../features/admin/ProvidersPage");
  return { default: mod.ProvidersPage };
});

const LazyDaemonPage = lazy(async () => {
  const mod = await import("../features/admin/DaemonPage");
  return { default: mod.DaemonPage };
});

const LazyWorkspacePage = lazy(async () => {
  const mod = await import("../features/workspace/WorkspacePage");
  return { default: mod.WorkspacePage };
});

function RouteFallback({ label }: { label: string }) {
  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-8">
      <LoadingSkeleton rows={4} label={label} />
    </main>
  );
}

const rootRoute = createRootRoute({
  component: () => (
    <AppShell>
      <Outlet />
    </AppShell>
  ),
  notFoundComponent: () => (
    <main className="mx-auto w-full max-w-3xl px-4 py-12">
      <EmptyState
        title="Page not found"
        description="The workspace route you opened does not exist."
        action={
          <Link
            to="/inbox"
            className="inline-flex items-center rounded-sm bg-ctrl-primary-bg px-3 py-1.5 text-label font-medium text-ctrl-primary-ink hover:bg-ctrl-primary-highlight"
          >
            Back to Inbox
          </Link>
        }
      />
    </main>
  ),
});

const indexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/",
  beforeLoad: () => {
    throw redirect({ to: "/inbox", replace: true });
  },
});

const legacyInboxRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/today",
  beforeLoad: ({ location }) => {
    throw redirect({ to: "/inbox", search: location.search, replace: true });
  },
});

const inboxRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/inbox",
  validateSearch: (search): { guide?: string } =>
    search.guide === "start" ? { guide: "start" } : {},
  component: InboxPage,
});

function coerceStringParam(value: unknown): string | undefined {
  if (typeof value === "string" && value.length > 0) {
    return value;
  }
  if (typeof value === "number" && Number.isFinite(value)) {
    return String(value);
  }
  return undefined;
}

function parsePlainSearch(searchStr: string): Record<string, unknown> {
  const params = new URLSearchParams(searchStr.startsWith("?") ? searchStr.slice(1) : searchStr);
  const out: Record<string, unknown> = {};
  for (const [k, v] of params.entries()) {
    out[k] = v;
  }
  return out;
}

function stringifyPlainSearch(search: Record<string, unknown>): string {
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(search)) {
    if (v === undefined || v === null || v === "") {
      continue;
    }
    params.set(k, String(v));
  }
  const encoded = params.toString();
  return encoded ? `?${encoded}` : "";
}

const workRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/work",
  validateSearch: (search: Record<string, unknown>): WorkSearchParams => {
    const out: WorkSearchParams = {};
    if (
      search.tab === "runs" ||
      search.tab === "items" ||
      search.tab === "queue" ||
      search.tab === "initiatives"
    ) {
      out.tab = search.tab as WorkTab;
    }
    if (
      search.status === "active" ||
      search.status === "waiting" ||
      search.status === "running" ||
      search.status === "finished" ||
      search.status === "stopped" ||
      search.status === "all"
    ) {
      out.status = search.status as RunStatusFilter;
    }
    const initiative = coerceStringParam(search.initiative);
    if (out.tab === "initiatives" && initiative) out.initiative = initiative;
    const wf = coerceStringParam(search.workflow);
    if (wf) {
      out.workflow = wf;
    }
    const q = coerceStringParam(search.q);
    if (q) {
      out.q = q;
    }
    return out;
  },
  component: function WorkRouteView() {
    const search = workRoute.useSearch();
    return (
      <Suspense fallback={<RouteFallback label="Loading work" />}>
        <LazyWorkPage search={search} />
      </Suspense>
    );
  },
});

const newRunRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/new",
  validateSearch: (search: Record<string, unknown>): NewRunSearch => {
    const workflow = coerceStringParam(search.workflow);
    const follows = coerceStringParam(search.follows);
    return { ...(workflow ? { workflow } : {}), ...(follows ? { follows } : {}) };
  },
  component: function NewRunRouteView() {
    return (
      <Suspense fallback={<RouteFallback label="Loading the run screen" />}>
        <LazyNewRunPage {...newRunRoute.useSearch()} />
      </Suspense>
    );
  },
});

const runsIndexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/runs",
  beforeLoad: () => {
    throw redirect({ to: "/work", replace: true });
  },
});

/** What opens beside the thread of a run, as its address says it. */
function evidenceSearch(search: Record<string, unknown>): EvidenceSearch {
  const place = coerceStringParam(search.place);
  const lines = coerceStringParam(search.lines);
  const block = coerceStringParam(search.in);
  const document = coerceStringParam(search.of);
  const record = RECORD_SECTIONS.find((section) => section === search.record);
  return {
    ...(place ? { place } : {}),
    ...(lines ? { lines } : {}),
    ...(block ? { in: block } : {}),
    ...(document ? { of: document } : {}),
    ...(record ? { record } : {}),
  };
}

const runRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/runs/$runId",
  // `raise=limit` is the link of a notice that a limit is near.
  validateSearch: (search: Record<string, unknown>): EvidenceSearch & { raise?: "limit" } => ({
    ...evidenceSearch(search),
    ...(search.raise === "limit" ? { raise: "limit" } : {}),
  }),
  component: function RunRouteView() {
    const { runId } = runRoute.useParams();
    const { raise, ...evidence } = runRoute.useSearch();
    return (
      <RunOnScreen
        runId={runId}
        decisionId={null}
        search={evidence}
        raisesLimit={raise === "limit"}
      />
    );
  },
});

/** The window of the run, starting at one of its decisions. */
const decisionRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/runs/$runId/decisions/$decisionId",
  validateSearch: evidenceSearch,
  component: function DecisionRouteView() {
    const { runId, decisionId } = decisionRoute.useParams();
    return <RunOnScreen runId={runId} decisionId={decisionId} search={decisionRoute.useSearch()} />;
  },
});

function RunOnScreen({
  runId,
  decisionId,
  search,
  raisesLimit = false,
}: {
  runId: string;
  decisionId: string | null;
  search: EvidenceSearch;
  raisesLimit?: boolean;
}) {
  return (
    <Suspense fallback={<RouteFallback label="Loading run" />}>
      <RunPage
        key={runId}
        runId={runId}
        decisionId={decisionId}
        search={search}
        raisesLimit={raisesLimit}
      />
    </Suspense>
  );
}

const healthRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/health",
  validateSearch: (search: Record<string, unknown>): HealthSearchParams => {
    const out: HealthSearchParams = {};
    if (search.range === "7d" || search.range === "30d" || search.range === "90d") {
      out.range = search.range;
    }
    const project = coerceStringParam(search.project) ?? coerceStringParam(search.repo);
    if (project) {
      out.project = project;
    }
    return out;
  },
  component: function HealthRouteView() {
    const search = healthRoute.useSearch();
    return (
      <Suspense fallback={<RouteFallback label="Loading health" />}>
        <LazyHealthPage search={search} />
      </Suspense>
    );
  },
});

const knowledgeRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/knowledge",
  validateSearch: (search: Record<string, unknown>): KnowledgeSearchParams => {
    const out: KnowledgeSearchParams = {};
    if (search.tab === "sources" || search.tab === "search" || search.tab === "proposals") {
      out.tab = search.tab as KnowledgeTab;
    }
    const q = coerceStringParam(search.q);
    if (q) {
      out.q = q;
    }
    return out;
  },
  component: function KnowledgeRouteView() {
    const search = knowledgeRoute.useSearch();
    return (
      <Suspense fallback={<RouteFallback label="Loading knowledge" />}>
        <LazyKnowledgePage search={search} />
      </Suspense>
    );
  },
});

const editorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/editor",
  validateSearch: (search): WorkflowCatalogSearch => {
    const fromRun = coerceStringParam(search.fromRun)?.trim();
    return {
      ...(search.create !== undefined
        ? { create: search.create === "true" || search.create === true }
        : {}),
      ...(fromRun ? { fromRun } : {}),
    };
  },
  component: () => (
    <Suspense fallback={<RouteFallback label="Loading workflows" />}>
      <LazyWorkflowsListPage {...editorRoute.useSearch()} />
    </Suspense>
  ),
});

const editorWorkflowRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/editor/$workflow",
  validateSearch: (search: Record<string, unknown>): EditorSearchParams => {
    const out: EditorSearchParams = {};
    const run = coerceStringParam(search.run);
    if (run) {
      out.run = run;
    }
    const place = coerceStringParam(search.place);
    if (place) {
      out.place = place;
    }
    return out;
  },
  component: function EditorWorkflowRouteView() {
    const { workflow } = editorWorkflowRoute.useParams();
    const search = editorWorkflowRoute.useSearch();
    return (
      <Suspense fallback={<RouteFallback label={`Loading workflow ${workflow}`} />}>
        <LazyWorkflowStudioPage key={workflow} workflowName={workflow} search={search} />
      </Suspense>
    );
  },
});

const settingsIndexRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings",
  beforeLoad: () => {
    throw redirect({ to: "/settings/$scope", params: { scope: "projects" }, replace: true });
  },
});

const settingsScopeRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/settings/$scope",
  validateSearch: (search: Record<string, unknown>): SettingsSearchParams => {
    const profile = coerceStringParam(search.takes_over_from);
    const organization = coerceStringParam(search.organization);
    const owner = coerceStringParam(search.owner);
    const project = coerceStringParam(search.project);
    return {
      ...(profile ? { takes_over_from: profile } : {}),
      ...(organization ? { organization } : {}),
      ...(owner ? { owner } : {}),
      ...(project ? { project } : {}),
    };
  },
  component: function SettingsScopeRouteView() {
    const { scope } = settingsScopeRoute.useParams();
    return (
      <Suspense fallback={<RouteFallback label="Loading settings" />}>
        <LazySettingsPage scope={settingsScope(scope)} />
      </Suspense>
    );
  },
});

const packsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/packs",
  component: () => (
    <Suspense fallback={<RouteFallback label="Loading packs" />}>
      <LazyPacksPage />
    </Suspense>
  ),
});

const providersRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/providers",
  component: () => (
    <Suspense fallback={<RouteFallback label="Loading providers" />}>
      <LazyProvidersPage />
    </Suspense>
  ),
});

const daemonRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/daemon",
  component: () => (
    <Suspense fallback={<RouteFallback label="Loading daemon" />}>
      <LazyDaemonPage />
    </Suspense>
  ),
});

const workspaceRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/workspace",
  validateSearch: (search: Record<string, unknown>): WorkspaceSearchParams => {
    const out: WorkspaceSearchParams = {};
    if (
      search.tab === "overview" ||
      search.tab === "projects" ||
      search.tab === "knowledge" ||
      search.tab === "members" ||
      search.tab === "operations" ||
      search.tab === "automations" ||
      search.tab === "settings"
    ) {
      out.tab = search.tab as WorkspaceTab;
    }
    return out;
  },
  component: function WorkspaceRouteView() {
    const search = workspaceRoute.useSearch();
    return (
      <Suspense fallback={<RouteFallback label="Loading workspace" />}>
        <LazyWorkspacePage search={search} />
      </Suspense>
    );
  },
});

const queueRedirectRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/queue",
  beforeLoad: () => {
    throw redirect({ to: "/work", search: { tab: "queue" }, replace: true });
  },
});

const initiativesRedirectRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/initiatives",
  beforeLoad: () => {
    throw redirect({ to: "/work", search: { tab: "initiatives" }, replace: true });
  },
});

const routeTree = rootRoute.addChildren([
  indexRoute,
  legacyInboxRoute,
  inboxRoute,
  workRoute,
  newRunRoute,
  runsIndexRoute,
  runRoute,
  decisionRoute,
  healthRoute,
  knowledgeRoute,
  editorRoute,
  editorWorkflowRoute,
  settingsIndexRoute,
  settingsScopeRoute,
  packsRoute,
  providersRoute,
  daemonRoute,
  workspaceRoute,
  queueRedirectRoute,
  initiativesRedirectRoute,
]);

function RouteErrorComponent({ error, reset }: ErrorComponentProps) {
  const routerInstance = useRouter();
  const [reloading, setReloading] = useState(false);

  useEffect(() => {
    if (isChunkLoadError(error) && tryChunkReloadRecovery()) {
      setReloading(true);
    }
  }, [error]);

  return (
    <ErrorFallback
      error={error}
      reloading={reloading}
      insideRouter
      onRetry={() => {
        reset();
        void routerInstance.invalidate();
      }}
    />
  );
}

export const router = createRouter({
  routeTree,
  defaultPreload: "intent",
  defaultErrorComponent: RouteErrorComponent,
  parseSearch: parsePlainSearch,
  stringifySearch: stringifyPlainSearch,
});

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}
