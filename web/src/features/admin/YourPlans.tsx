// What is left of the plan of each account, asked again each time the screen comes up.

import { QuotaWindows } from "../../components/QuotaWindows";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { formatRelativeAge } from "../../lib/format";
import type { Billing } from "../../protocol/generated";
import { useProviderQuotas } from "../../protocol/queries";
import { ProviderMark } from "../models/ProviderMark";

const SIGNED_IN: Record<Billing, string> = {
  plan: "Signed in with a plan",
  api_key: "Billed to your API key",
};

export function YourPlans({ project, now }: { project: string | null; now: number }) {
  const { data, error, isLoading } = useProviderQuotas(project);
  const known = data?.providers.filter(
    ({ billing, windows, note }) => billing || windows.length > 0 || note,
  );
  return (
    <section aria-labelledby="your-plans" className="space-y-3">
      <h2 id="your-plans" className="text-title3 text-ink-primary">
        Your plans
      </h2>
      {error ? (
        <ErrorBanner error={error} />
      ) : isLoading || !known ? (
        <LoadingSkeleton rows={2} label="Loading your plans" />
      ) : known.length === 0 ? (
        <p className="text-body text-ink-muted">
          No provider says how much of a plan is used. One does after its first session.
        </p>
      ) : (
        <div className="divide-y divide-border-subtle rounded-lg border border-border-subtle bg-surface-base">
          {known.map(({ provider, provider_name, cli, billing, windows, read_at, note }) => (
            <div key={provider} className="space-y-3 px-4 py-4">
              <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
                <h3 className="flex min-w-0 items-center gap-2 text-body font-semibold text-ink-primary">
                  <ProviderMark cli={cli ?? null} />
                  {provider_name}
                </h3>
                <span
                  className="text-caption text-ink-muted"
                  title={read_at ? `Read ${formatRelativeAge(read_at, now)}` : undefined}
                >
                  {billing ? SIGNED_IN[billing] : null}
                </span>
              </div>
              {windows.length > 0 ? (
                <QuotaWindows of={provider_name} windows={windows} now={now} />
              ) : billing === "plan" && !note ? (
                <p className="text-label text-ink-muted">It does not say how much is used.</p>
              ) : null}
              {note ? <p className="text-label text-ink-muted">{note}</p> : null}
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
