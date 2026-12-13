import { Link, useNavigate } from "@tanstack/react-router";
import { Activity, BookOpen, FileCode2, Settings } from "lucide-react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  PolicyDisabledNotice,
} from "../../components/StateNotice";
import { TonePill } from "../../components/ui";
import { formatTokens } from "../../lib/format";
import { type DensityPreference, type ThemePreference, useTheme } from "../../lib/theme";
import {
  useConfig,
  useKnowledgeSources,
  useMetricsSummary,
  usePolicyStatus,
  useWorkflows,
} from "../../protocol/queries";

export function HealthPage() {
  const policyQuery = usePolicyStatus();
  const metricsQuery = useMetricsSummary();

  const metricsPolicyOff = policyQuery.data?.policy.metrics_allowed === false;
  const flow = metricsQuery.data?.flow;
  const quality = metricsQuery.data?.quality_rework;
  const economics = metricsQuery.data?.economics;

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div>
        <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
          Factory telemetry
        </p>
        <h1 className="mt-1 text-title1 text-ink-primary">Health</h1>
      </div>

      {metricsPolicyOff ? (
        <PolicyDisabledNotice
          title="Telemetry disabled by organization policy"
          reason="Your active organization policy sets metrics_allowed to false. Runs continue executing normally without telemetry collection."
        />
      ) : metricsQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading health summary" />
      ) : metricsQuery.isError ? (
        <ErrorBanner error={metricsQuery.error} onRetry={() => void metricsQuery.refetch()} />
      ) : flow ? (
        <div className="space-y-4">
          <section className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <StatTile label="Runs" value={String(flow.total_runs)} />
            <StatTile label="Delivered" value={`${flow.delivered_runs} / ${flow.total_runs}`} />
            <StatTile label="Open findings" value={String(quality?.open_findings ?? 0)} />
            <StatTile
              label="Weighted tokens"
              value={formatTokens(economics?.total_weighted_tokens ?? 0)}
            />
          </section>
          <div className="text-label">
            <Link
              to="/work"
              search={{ status: "all" }}
              className="text-tone-accent-fg hover:underline"
            >
              Inspect all runs in Work →
            </Link>
          </div>
        </div>
      ) : (
        <EmptyState
          title="No telemetry recorded yet"
          description="Completed runs will populate delivery, quality, and token totals here."
        />
      )}
    </main>
  );
}

function StatTile({ label, value }: { label: string; value: string }) {
  return (
    <div className="rounded-md border border-border-subtle bg-surface-base p-4">
      <div className="flex items-center gap-1.5 text-caption text-ink-muted">
        <Activity className="h-3.5 w-3.5" />
        <span>{label}</span>
      </div>
      <p className="mt-1 text-title2 text-ink-primary tabular-nums">{value}</p>
    </div>
  );
}

export function KnowledgePage() {
  const sourcesQuery = useKnowledgeSources();
  const sources = sourcesQuery.data?.sources ?? [];

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div>
        <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
          Federated context
        </p>
        <h1 className="mt-1 text-title1 text-ink-primary">Knowledge</h1>
      </div>

      {sourcesQuery.isError ? (
        <ErrorBanner error={sourcesQuery.error} onRetry={() => void sourcesQuery.refetch()} />
      ) : sourcesQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading knowledge sources" />
      ) : sources.length === 0 ? (
        <EmptyState
          title="No knowledge sources configured"
          description="Mount local, Git mirror, or RAG knowledge sources in your project configuration."
        />
      ) : (
        <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
          {sources.map((src) => (
            <li
              key={src.source_id}
              className="flex flex-wrap items-center justify-between gap-3 px-4 py-3.5"
            >
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <BookOpen className="h-4 w-4 text-ink-muted" />
                  <span className="text-title3 text-ink-primary">{src.source_id}</span>
                  <TonePill tone="info">{src.kind}</TonePill>
                  {src.required ? <TonePill tone="warning">required</TonePill> : null}
                </div>
                <p className="font-mono text-caption text-ink-muted truncate">{src.location}</p>
              </div>
              {src.pinned_sha ? (
                <TonePill tone="neutral">{src.pinned_sha.slice(0, 10)}</TonePill>
              ) : null}
            </li>
          ))}
        </ul>
      )}
    </main>
  );
}

export function WorkflowsListPage() {
  const workflowsQuery = useWorkflows();
  const workflows = workflowsQuery.data?.items ?? [];

  return (
    <main className="mx-auto w-full max-w-5xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div>
        <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
          Definitions
        </p>
        <h1 className="mt-1 text-title1 text-ink-primary">Workflows</h1>
      </div>

      {workflowsQuery.isError ? (
        <ErrorBanner error={workflowsQuery.error} onRetry={() => void workflowsQuery.refetch()} />
      ) : workflowsQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading workflows" />
      ) : workflows.length === 0 ? (
        <EmptyState
          title="No workflows found"
          description="Add a workflow YAML file under .yunta/workflows/ or install a pack."
        />
      ) : (
        <ul className="divide-y divide-border-subtle rounded-md border border-border-subtle bg-surface-base">
          {workflows.map((wf) => (
            <li
              key={`${wf.name}:${JSON.stringify(wf.place)}`}
              className="flex items-center justify-between gap-3 px-4 py-3"
            >
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <FileCode2 className="h-4 w-4 text-ink-muted" />
                  <span className="font-mono text-code font-medium text-ink-primary">
                    {wf.name}
                  </span>
                  <TonePill tone="neutral">{wf.node_count} nodes</TonePill>
                </div>
                <p className="mt-0.5 text-body text-ink-muted">{wf.description}</p>
              </div>
            </li>
          ))}
        </ul>
      )}
    </main>
  );
}

export type SettingsScope = "person" | "project" | "organization";

export function SettingsPage({ scope }: { scope: SettingsScope }) {
  const navigate = useNavigate();
  const { theme, density, setTheme, setDensity } = useTheme();
  const configQuery = useConfig(
    scope === "project" ? "project" : scope === "person" ? "person" : undefined,
  );
  const policyQuery = usePolicyStatus();

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex items-center gap-2.5">
        <Settings className="h-5 w-5 text-ink-muted" />
        <h1 className="text-title1 text-ink-primary">Settings</h1>
      </div>

      <div
        role="tablist"
        aria-label="Settings scope"
        className="flex items-center gap-1 border-b border-border-subtle"
      >
        {(
          [
            ["person", "Person"],
            ["project", "Project"],
            ["organization", "Organization"],
          ] as const
        ).map(([key, label]) => (
          <button
            key={key}
            role="tab"
            type="button"
            aria-selected={scope === key}
            onClick={() =>
              void navigate({ to: "/settings/$scope", params: { scope: key }, replace: true })
            }
            className={`border-b-2 px-3.5 py-2 text-label font-medium cursor-pointer ${
              scope === key
                ? "border-tone-accent-solid text-ink-primary"
                : "border-transparent text-ink-muted hover:text-ink-primary"
            }`}
          >
            {label}
          </button>
        ))}
      </div>

      {scope === "person" ? (
        <div className="space-y-4">
          <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-4">
            <h2 className="text-title3 text-ink-primary">Appearance & density</h2>
            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <div>
                <label htmlFor="settings-theme" className="block text-label text-ink-primary">
                  Theme
                </label>
                <select
                  id="settings-theme"
                  value={theme}
                  onChange={(e) => setTheme(e.target.value as ThemePreference)}
                  className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
                >
                  <option value="system">System</option>
                  <option value="light">Light</option>
                  <option value="dark">Dark</option>
                  <option value="high-contrast-light">High contrast (Light)</option>
                  <option value="high-contrast-dark">High contrast (Dark)</option>
                </select>
              </div>

              <div>
                <label htmlFor="settings-density" className="block text-label text-ink-primary">
                  Density
                </label>
                <select
                  id="settings-density"
                  value={density}
                  onChange={(e) => setDensity(e.target.value as DensityPreference)}
                  className="mt-1.5 w-full rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary"
                >
                  <option value="compact">Compact</option>
                  <option value="default">Default</option>
                  <option value="comfortable">Comfortable</option>
                </select>
              </div>
            </div>
          </section>

          <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-2">
            <h2 className="text-title3 text-ink-primary">Operations</h2>
            <div className="flex flex-wrap gap-3 text-label">
              <Link to="/packs" className="text-tone-accent-fg hover:underline">
                Packs →
              </Link>
              <Link to="/providers" className="text-tone-accent-fg hover:underline">
                Providers →
              </Link>
              <Link to="/daemon" className="text-tone-accent-fg hover:underline">
                Daemon →
              </Link>
            </div>
          </section>
        </div>
      ) : scope === "project" ? (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-3">
          <h2 className="text-title3 text-ink-primary">Project configuration</h2>
          {configQuery.isLoading ? (
            <LoadingSkeleton rows={2} label="Loading project configuration" />
          ) : configQuery.isError ? (
            <ErrorBanner error={configQuery.error} />
          ) : configQuery.data && "source" in configQuery.data ? (
            <pre className="overflow-x-auto rounded-sm bg-surface-subtle p-3.5 font-mono text-code text-ink-body">
              {configQuery.data.source || "# No project config file yet"}
            </pre>
          ) : (
            <pre className="overflow-x-auto rounded-sm bg-surface-subtle p-3.5 font-mono text-code text-ink-body">
              {JSON.stringify(configQuery.data, null, 2)}
            </pre>
          )}
        </section>
      ) : (
        <section className="rounded-md border border-border-subtle bg-surface-base p-5 space-y-3">
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-title3 text-ink-primary">Organization policy ceilings</h2>
            <TonePill tone={policyQuery.data?.active ? "info" : "neutral"}>
              {policyQuery.data?.active ? "active" : "not configured"}
            </TonePill>
          </div>
          {policyQuery.isLoading ? (
            <LoadingSkeleton rows={2} label="Loading organization policy" />
          ) : policyQuery.isError ? (
            <ErrorBanner error={policyQuery.error} />
          ) : (
            <pre className="overflow-x-auto rounded-sm bg-surface-subtle p-3.5 font-mono text-code text-ink-body">
              {JSON.stringify(policyQuery.data?.policy ?? {}, null, 2)}
            </pre>
          )}
        </section>
      )}
    </main>
  );
}
