import { Cpu } from "lucide-react";
import { EmptyState, ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { TonePill } from "../../components/ui";
import { useProviderModels, useProviders } from "../../protocol/queries";

export function ProvidersPage() {
  const providersQuery = useProviders();
  const modelsQuery = useProviderModels();

  const providers = providersQuery.data ?? [];
  const modelCatalogs = modelsQuery.data ?? [];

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

      {providersQuery.isError ? (
        <ErrorBanner error={providersQuery.error} onRetry={() => void providersQuery.refetch()} />
      ) : null}

      {providersQuery.isLoading ? (
        <LoadingSkeleton rows={3} label="Loading providers" />
      ) : providers.length === 0 ? (
        <EmptyState
          title="No providers registered"
          description="Configure a runner provider in your Yunta configuration to run agent sessions."
        />
      ) : (
        <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
          {providers.map((provider) => {
            const catalog = modelCatalogs.find((c) => c.provider === provider.id);
            const providerModels = catalog?.models ?? [];
            return (
              <section
                key={provider.id}
                className="rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
              >
                <div className="flex items-center justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <Cpu className="h-4 w-4 text-ink-muted" />
                    <h2 className="text-title3 text-ink-primary">{provider.id}</h2>
                  </div>
                  <TonePill tone={provider.available ? "success" : "danger"}>
                    {provider.available ? "available" : "unavailable"}
                  </TonePill>
                </div>

                <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 text-caption">
                  <dt className="text-ink-muted">Binary</dt>
                  <dd className="font-mono text-ink-primary truncate">{provider.binary}</dd>
                  <dt className="text-ink-muted">Loopback IPC</dt>
                  <dd className="text-ink-body">
                    {provider.loopback_ipc ? "allowed" : "disabled"}
                  </dd>
                  <dt className="text-ink-muted">Egress hosts</dt>
                  <dd className="font-mono text-ink-body">
                    {provider.hosts.length > 0 ? provider.hosts.join(", ") : "none"}
                  </dd>
                </dl>

                {providerModels.length > 0 ? (
                  <div>
                    <p className="text-caption font-medium text-ink-muted">Models</p>
                    <div className="mt-1.5 flex flex-wrap gap-1.5">
                      {providerModels.map((m) => (
                        <span
                          key={m}
                          className="rounded-xs border border-border-subtle bg-surface-subtle px-2 py-0.5 font-mono text-caption text-ink-body"
                        >
                          {m}
                        </span>
                      ))}
                    </div>
                  </div>
                ) : null}
              </section>
            );
          })}
        </div>
      )}
    </main>
  );
}
