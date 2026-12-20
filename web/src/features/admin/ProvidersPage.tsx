import { Cpu } from "lucide-react";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { type SemanticTone, TonePill } from "../../components/ui";
import type {
  GatewayStatusState,
  ModelDiscoverySource,
  ProviderGatewayStatusView,
  ProviderModelCatalogView,
} from "../../protocol/generated";
import { useMaintenanceState, useProviderModels, useProviders } from "../../protocol/queries";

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
      {gateway.detail ? (
        <p className="text-caption text-tone-danger-fg break-words">{gateway.detail}</p>
      ) : null}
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
  const { maintenanceReason, workspaceReady } = useMaintenanceState();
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
