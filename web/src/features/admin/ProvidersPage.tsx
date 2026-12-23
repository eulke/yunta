import { Cpu } from "lucide-react";
import { useState } from "react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, type SemanticTone, TonePill } from "../../components/ui";
import { hasMinimumRole } from "../../protocol/client";
import type {
  GatewayStatusState,
  LaunchIssueView,
  ModelDiscoverySource,
  ProbeStepState,
  ProviderGatewayStatusView,
  ProviderModelCatalogView,
  ProviderProbeResult,
} from "../../protocol/generated";
import {
  useMaintenanceState,
  useProviderModels,
  useProviderProbeMutation,
  useProviders,
} from "../../protocol/queries";

const GATEWAY_STATE_META: Record<GatewayStatusState, { label: string; tone: SemanticTone }> = {
  configured: { label: "Configured", tone: "success" },
  dynamic: { label: "Dynamic", tone: "info" },
  invalid: { label: "Invalid", tone: "danger" },
  policy_denied: { label: "Policy denied", tone: "danger" },
};

function ProviderGatewayBlock({ gateway }: { gateway: ProviderGatewayStatusView }) {
  const stateMeta = GATEWAY_STATE_META[gateway.state];
  return (
    <div className="space-y-1.5 border-t border-border-subtle pt-2.5 min-w-0">
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="text-caption font-medium text-ink-muted mr-1">Gateway</span>
        <span className="font-mono text-caption text-ink-primary">
          {gateway.builtin ? "yunta-server" : "declared"}
        </span>
        <TonePill tone={stateMeta.tone}>{stateMeta.label}</TonePill>
        <TonePill tone="neutral">{gateway.access}</TonePill>
      </div>
      <p className="text-caption text-ink-muted break-words">
        Origin:{" "}
        <span className="font-mono text-ink-body break-all">
          {gateway.origin ??
            (gateway.state === "dynamic"
              ? "dynamic (resolved at launch)"
              : gateway.state === "configured"
                ? "managed"
                : "unavailable")}
        </span>
      </p>
    </div>
  );
}

/** What stops a session of the provider, in the launch value's own words. */
function ProviderIssuesBlock({ issues }: { issues: LaunchIssueView[] }) {
  return (
    <ul className="space-y-1.5 border-t border-border-subtle pt-2.5 min-w-0">
      {issues.map((issue) => (
        <li key={`${issue.code}:${issue.message}`} className="space-y-0.5">
          <p className="text-caption text-tone-danger-fg break-words">
            {issue.message} <span className="font-mono">({issue.code})</span>
          </p>
          <p className="text-caption text-ink-muted break-words">fix: {issue.fix}</p>
        </li>
      ))}
    </ul>
  );
}

const STEP_META: Record<ProbeStepState, { glyph: string; className: string }> = {
  passed: { glyph: "\u2713", className: "text-tone-success-fg" },
  failed: { glyph: "\u2715", className: "text-tone-danger-fg" },
  not_run: { glyph: "\u00b7", className: "text-ink-muted" },
};

/** One probe answer as the daemon typed it: the CLI, the machine, the plan, the proof, the verdict. */
export function ProbeResultView({ result }: { result: ProviderProbeResult }) {
  const cli = [result.cli.name, result.cli.version, result.cli.path].filter(Boolean).join("  ");
  return (
    <div className="space-y-2 font-mono text-caption min-w-0">
      <p className="text-ink-primary font-medium break-all">{cli}</p>
      {result.machine ? (
        <div className="space-y-0.5">
          <p className="text-ink-primary font-medium">This machine</p>
          {result.machine.files.map((file) => (
            <p key={file} className="text-ink-body break-all">
              managed settings {file}
            </p>
          ))}
          {result.machine.settings.map((setting) => (
            <p key={setting.key} className="text-ink-body break-all">
              {setting.key} {setting.value ?? "set, not shown"}
            </p>
          ))}
          {(result.machine.unreadable ?? []).map((reason) => (
            <p key={reason} className="text-tone-warning-fg break-words">
              unreadable {reason}
            </p>
          ))}
          <p className="text-ink-muted break-words">{result.machine.note}</p>
        </div>
      ) : null}
      <div className="space-y-0.5">
        <p className="text-ink-primary font-medium">Plan (loads: {result.plan.loads})</p>
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5">
          {result.plan.lines.map((line) => (
            <div key={line.part} className="contents">
              <dt className="text-ink-muted">{line.part}</dt>
              {line.problem ? (
                <dd className="min-w-0 break-words">
                  <span className="text-tone-danger-fg">
                    {STEP_META.failed.glyph} {line.problem.message}
                  </span>
                  <span className="block text-ink-muted">fix: {line.problem.fix}</span>
                </dd>
              ) : (
                <dd className="min-w-0 text-ink-body break-words">
                  {line.text}
                  {line.detail ? <span className="text-ink-muted"> {line.detail}</span> : null}
                </dd>
              )}
            </div>
          ))}
        </dl>
      </div>
      {result.proof.length > 0 ? (
        <div className="space-y-0.5">
          <p className="text-ink-primary font-medium">Proof</p>
          <ul className="space-y-0.5">
            {result.proof.map((step) => (
              <li
                key={step.step.kind === "host" ? `host:${step.step.host}` : step.step.kind}
                className="break-words"
              >
                <span className={STEP_META[step.state].className}>
                  {STEP_META[step.state].glyph} {step.text}
                </span>
                {(step.seen ?? []).map((seen) => (
                  <span key={seen} className="block pl-4 text-ink-muted break-all">
                    {seen}
                  </span>
                ))}
                {step.fix ? (
                  <span className="block pl-4 text-ink-muted break-words">fix: {step.fix}</span>
                ) : null}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      <p
        className={`font-medium ${result.problems === 0 ? "text-tone-success-fg" : "text-tone-danger-fg"}`}
      >
        {result.verdict}
      </p>
    </div>
  );
}

/** What proves one provider launches, and the last answer it got. */
function ProviderProbeBlock({ providerId }: { providerId: string }) {
  const probe = useProviderProbeMutation();
  const [confirming, setConfirming] = useState(false);
  const failure = probe.error?.message;
  const send = (turn: boolean) => {
    setConfirming(false);
    probe.mutate({ provider: providerId, ...(turn ? { turn } : {}) });
  };
  return (
    <div className="space-y-2 border-t border-border-subtle pt-2.5 min-w-0">
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" disabled={probe.isPending} onClick={() => send(false)}>
          {probe.isPending ? "Probing" : "Probe"}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={probe.isPending}
          aria-expanded={confirming}
          onClick={() => setConfirming(!confirming)}
        >
          Test with one turn
        </Button>
        {!probe.data && !failure ? (
          <span className="text-caption text-ink-muted">
            A probe shows how this provider would launch on the daemon's machine and proves each
            step; no turn is sent.
          </span>
        ) : null}
      </div>
      {confirming ? (
        <div className="space-y-2 rounded-md border border-tone-warning-border bg-tone-warning-bg p-3">
          <p className="text-body text-ink-primary">
            Send one test turn to {providerId}? It uses tokens and may incur a charge.
          </p>
          <div className="flex flex-wrap gap-2">
            <Button size="sm" onClick={() => send(true)}>
              Send one test turn
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setConfirming(false)}>
              Cancel
            </Button>
          </div>
        </div>
      ) : null}
      {failure ? (
        <p className="text-caption text-tone-danger-fg break-words">Probe failed: {failure}</p>
      ) : null}
      {probe.data ? <ProbeResultView result={probe.data} /> : null}
    </div>
  );
}

const DISCOVERY_SOURCE_META: Record<ModelDiscoverySource, { label: string; tone: SemanticTone }> = {
  live: { label: "Live", tone: "success" },
  observed: { label: "Observed", tone: "info" },
  rolling_aliases: { label: "Rolling aliases", tone: "accent" },
  unavailable: { label: "Unavailable", tone: "warning" },
};

function ProviderModelCatalogBlock({ catalog }: { catalog: ProviderModelCatalogView }) {
  const sourceMeta = DISCOVERY_SOURCE_META[catalog.source];
  const providerModels = catalog.models ?? [];

  return (
    <div className="space-y-2 border-t border-border-subtle pt-2.5 min-w-0">
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="text-caption font-medium text-ink-muted mr-1">Models</span>
        {catalog.supports_auto ? <TonePill tone="info">Auto (provider default)</TonePill> : null}
        <TonePill tone={sourceMeta.tone}>{sourceMeta.label}</TonePill>
      </div>

      {catalog.default_model ? (
        <p className="text-caption text-ink-muted break-words">
          Default model:{" "}
          <span className="font-mono text-ink-primary break-all">{catalog.default_model}</span>
        </p>
      ) : null}

      {providerModels.length > 0 ? (
        <div className="flex flex-wrap gap-1.5">
          {providerModels.map((m) => (
            <span
              key={m}
              className={`rounded-xs border px-2 py-0.5 font-mono text-caption break-all ${
                m === catalog.default_model
                  ? "border-tone-accent-border bg-tone-accent-bg/40 text-tone-accent-fg"
                  : "border-border-subtle bg-surface-subtle text-ink-body"
              }`}
            >
              {m}
            </span>
          ))}
        </div>
      ) : !catalog.note ? (
        <p className="text-caption text-ink-muted">No discovered model IDs yet.</p>
      ) : null}

      {catalog.note ? (
        <p className="text-caption text-ink-muted break-words">{catalog.note}</p>
      ) : null}
    </div>
  );
}

export function ProvidersPage() {
  const { maintenanceReason, workspaceReady, initQuery } = useMaintenanceState();
  const providersQuery = useProviders(workspaceReady);
  const modelsQuery = useProviderModels(workspaceReady);

  const providers = providersQuery.data ?? [];
  const modelCatalogs = modelsQuery.data ?? [];
  const providerIds = new Set(providers.map((p) => p.id));
  const standaloneCatalogs = modelCatalogs.filter((c) => !providerIds.has(c.provider));
  const hasAnyEntries = providers.length > 0 || standaloneCatalogs.length > 0;

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div>
        <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
          Operations
        </p>
        <h1 className="mt-1 text-title1 text-ink-primary">Providers</h1>
        <p className="mt-1 text-body text-ink-muted">
          Agent CLI drivers, availability, egress hosts, and discovered models.
        </p>
      </div>

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : (
        <>
          {providersQuery.isError ? (
            <ErrorBanner
              error={providersQuery.error}
              onRetry={() => void providersQuery.refetch()}
            />
          ) : null}

          {modelsQuery.isError ? (
            <ErrorBanner error={modelsQuery.error} onRetry={() => void modelsQuery.refetch()} />
          ) : null}

          {!workspaceReady || providersQuery.isLoading || modelsQuery.isLoading ? (
            <LoadingSkeleton rows={3} label="Loading providers" />
          ) : !hasAnyEntries ? (
            <EmptyState
              title="No providers registered"
              description="Configure a runner provider in your Yunta configuration to run agent sessions."
            />
          ) : (
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
              {providers.map((provider) => {
                const catalog = modelCatalogs.find((c) => c.provider === provider.id);
                return (
                  <section
                    key={provider.id}
                    className="min-w-0 rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-2 min-w-0">
                        <Cpu className="h-4 w-4 text-ink-muted shrink-0" />
                        <h2 className="text-title3 text-ink-primary truncate">{provider.id}</h2>
                      </div>
                      <TonePill tone={provider.available ? "success" : "danger"}>
                        {provider.available ? "available" : "unavailable"}
                      </TonePill>
                    </div>

                    <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 text-caption">
                      <dt className="text-ink-muted">Binary</dt>
                      <dd className="min-w-0 font-mono text-ink-primary truncate">
                        {provider.binary}
                      </dd>
                      <dt className="text-ink-muted">Loopback IPC</dt>
                      <dd className="min-w-0 text-ink-body">
                        {provider.loopback_ipc ? "allowed" : "disabled"}
                      </dd>
                      <dt className="text-ink-muted">Egress hosts</dt>
                      <dd className="min-w-0 font-mono text-ink-body break-words">
                        {provider.hosts.length > 0 ? provider.hosts.join(", ") : "none"}
                      </dd>
                    </dl>

                    {provider.gateway ? <ProviderGatewayBlock gateway={provider.gateway} /> : null}
                    {provider.issues && provider.issues.length > 0 ? (
                      <ProviderIssuesBlock issues={provider.issues} />
                    ) : null}
                    {hasMinimumRole(initQuery.data?.role, "admin") ? (
                      <ProviderProbeBlock providerId={provider.id} />
                    ) : null}

                    {catalog ? <ProviderModelCatalogBlock catalog={catalog} /> : null}
                  </section>
                );
              })}

              {standaloneCatalogs.map((catalog) => (
                <section
                  key={catalog.provider}
                  className="min-w-0 rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2 min-w-0">
                      <Cpu className="h-4 w-4 text-ink-muted shrink-0" />
                      <h2 className="text-title3 text-ink-primary truncate">{catalog.provider}</h2>
                    </div>
                  </div>
                  <ProviderModelCatalogBlock catalog={catalog} />
                </section>
              ))}
            </div>
          )}
        </>
      )}
    </main>
  );
}
