// What each model costs here, where that price comes from, and the price a person sets of their own.

// biome-ignore-all lint/a11y/noRedundantRoles: on a phone the table is laid out as blocks, and a browser can drop the role of a cell that is one.

import { RefreshCw } from "lucide-react";
import { type ReactNode, useId, useState } from "react";
import { AmountInput } from "../../components/AmountRow";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { amountError, writeAmount } from "../../lib/amounts";
import { formatDay, formatTimeOfDay, microsOf, writeDollars, writeTokens } from "../../lib/format";
import type { ModelPriceView, ProviderPricesView, Rate } from "../../protocol/generated";
import {
  useProviderPrices,
  useSetPriceMutation,
  useUpdatePricesMutation,
} from "../../protocol/queries";
import { ProviderMark } from "../models/ProviderMark";
import { PRICES_HIDDEN } from "../runs/usageWords";

export function ModelPrices({
  project,
  now,
  canSetPrice,
}: {
  project: string | null;
  now: number;
  canSetPrice: boolean;
}) {
  const { data, error, isLoading } = useProviderPrices(project);
  const [priced, setPriced] = useState<ModelPriceView | null>(null);
  return (
    <section aria-labelledby="model-prices" className="space-y-3">
      <div className="flex flex-wrap items-baseline justify-between gap-x-3">
        <h2 id="model-prices" className="text-title3 text-ink-primary">
          Prices of your models
        </h2>
        <span className="text-caption text-ink-muted">per million tokens</span>
      </div>
      {error ? (
        <ErrorBanner error={error} />
      ) : isLoading || !data ? (
        <LoadingSkeleton rows={3} label="Loading prices" />
      ) : (
        <div className="rounded-lg border border-border-subtle bg-surface-base">
          {data.models.length > 0 ? (
            <PriceTable models={data.models} onSetPrice={canSetPrice ? setPriced : null} />
          ) : (
            <p className="px-4 py-4 text-label text-ink-muted">
              The models in your agent profiles show here once Yunta has listed them, and the ones
              your runs use.
            </p>
          )}
          <PriceList prices={data} project={project} now={now} />
        </div>
      )}
      {priced ? <SetPriceDialog of={priced} onClose={() => setPriced(null)} /> : null}
    </section>
  );
}

const COLUMNS: readonly { name: string; shows: (rate: Rate) => ReactNode }[] = [
  { name: "New input", shows: (rate) => priceIn(rate, "input") },
  { name: "Cache read", shows: (rate) => priceIn(rate, "cache_read") },
  { name: "Cache write", shows: (rate) => <CacheWrite rate={rate} /> },
  { name: "Output", shows: (rate) => priceIn(rate, "output") },
];

// On a phone a row is a grid: a model and the origin of its cost, over its four prices.
const row =
  "max-sm:grid max-sm:grid-cols-4 max-sm:items-center max-sm:gap-y-1 max-sm:px-4 max-sm:py-2.5";
const cell =
  "whitespace-nowrap px-3 py-2.5 text-right tabular-nums max-sm:row-start-2 max-sm:p-0 max-sm:text-left max-sm:nth-5:text-right";

function PriceTable({
  models,
  onSetPrice,
}: {
  models: readonly ModelPriceView[];
  /** Absent for who cannot write the configuration. */
  onSetPrice: ((model: ModelPriceView) => void) | null;
}) {
  return (
    // A table wider than the screen moves inside its own box, which the keyboard reaches too.
    <section
      aria-label="Table of prices"
      // biome-ignore lint/a11y/noNoninteractiveTabindex: it scrolls, so a keyboard has to reach it.
      tabIndex={0}
      className="relative overflow-x-auto rounded-t-lg focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-border-focus"
    >
      <table
        className="w-full text-label text-ink-primary max-sm:block sm:min-w-[640px]"
        role="table"
      >
        <thead className="max-sm:block" role="rowgroup">
          <tr className={`text-caption text-ink-muted ${row}`} role="row">
            <th
              scope="col"
              className="px-4 py-2.5 text-left font-medium max-sm:sr-only"
              role="columnheader"
            >
              Model
            </th>
            {COLUMNS.map(({ name }) => (
              <th key={name} scope="col" className={`${cell} font-medium`} role="columnheader">
                {name}
              </th>
            ))}
            <th
              scope="col"
              className="px-4 py-2.5 text-left font-medium max-sm:sr-only"
              role="columnheader"
            >
              Cost comes from
            </th>
          </tr>
        </thead>
        <tbody className="max-sm:block" role="rowgroup">
          {models.map((model) => (
            <tr
              key={`${model.provider} ${model.model} ${model.over_context ?? 0}`}
              className={`border-t border-border-subtle ${row}`}
              role="row"
            >
              <th
                scope="row"
                className="px-4 py-2.5 text-left font-medium max-sm:col-span-2 max-sm:p-0"
                title={model.model}
                role="rowheader"
              >
                <span className="flex items-center gap-2 sm:whitespace-nowrap">
                  <ProviderMark cli={model.cli ?? null} size={14} />
                  <span>
                    {model.model_name}
                    {model.over_context ? (
                      <>
                        {", "}
                        <span className="whitespace-nowrap">
                          over {writeTokens(model.over_context)}
                        </span>
                      </>
                    ) : null}
                  </span>
                </span>
              </th>
              {COLUMNS.map(({ name, shows }) => (
                <td key={name} className={cell} role="cell">
                  {model.rate ? shows(model.rate) : null}
                </td>
              ))}
              <td
                className="px-4 py-2.5 max-sm:col-span-2 max-sm:col-start-3 max-sm:row-start-1 max-sm:p-0 max-sm:text-right max-sm:text-caption sm:whitespace-nowrap"
                role="cell"
              >
                <PriceOrigin of={model} onSetPrice={onSetPrice} />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}

/** One price of `rate`. A model that costs nothing has a price for each kind of token, `$0`. */
function priceIn(rate: Rate, kind: keyof Rate): string {
  const micros = microsOf(rate[kind]);
  const isFree = KINDS.every(({ key }) => microsOf(rate[key]) === 0);
  return micros > 0 || isFree ? writeDollars(micros) : "None";
}

/** What the cache keeps for five minutes, and for an hour when that has a price of its own. */
function CacheWrite({ rate }: { rate: Rate }) {
  const [short, long] = [priceIn(rate, "cache_write"), priceIn(rate, "cache_write_1h")];
  if (short === long) return short;
  return (
    <span title="For 5 minutes, or for an hour">
      {short} or {long}
      <span className="sr-only"> for an hour</span>
    </span>
  );
}

function PriceOrigin({
  of: model,
  onSetPrice,
}: {
  of: ModelPriceView;
  onSetPrice: ((model: ModelPriceView) => void) | null;
}) {
  const write = (label: string) =>
    onSetPrice ? (
      <>
        {" · "}
        <button
          type="button"
          aria-label={`${label} of ${model.model_name}`}
          className="cursor-pointer rounded-sm text-ink-primary underline underline-offset-4 hover:text-tone-accent-fg focus-visible:outline-2 focus-visible:outline-border-focus max-sm:py-3 pointer-coarse:py-3"
          onClick={() => onSetPrice(model)}
        >
          {label}
        </button>
      </>
    ) : null;
  switch (model.source) {
    case "reported":
      return `Reported by ${model.provider_name}`;
    case "published":
      return "Published price";
    case "yours":
      return <>Your price{write("Change price")}</>;
    case "unpriced":
      return (
        <>
          <span className="text-tone-warning-fg">No price</span>
          {write("Set price")}
        </>
      );
  }
}

function PriceList({
  prices: { hidden, updated_at, updates, problem },
  project,
  now,
}: {
  prices: ProviderPricesView;
  project: string | null;
  now: number;
}) {
  const update = useUpdatePricesMutation(project);
  const from = updated_at
    ? `Published prices, updated ${formatDay(updated_at, now)} at ${formatTimeOfDay(updated_at)}`
    : "Published prices, as they come with Yunta";
  return (
    <div className="space-y-3 border-t border-border-subtle px-4 py-3">
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <div className="min-w-0 space-y-1 text-caption text-ink-muted" role="status">
          {hidden ? <p>{PRICES_HIDDEN}</p> : null}
          <p>{updates ? from : `${from}. The configuration turned updates off.`}</p>
          {problem && !update.error ? (
            <p className="text-tone-warning-fg [overflow-wrap:anywhere]">
              The last update failed: {problem}
            </p>
          ) : null}
        </div>
        {updates ? (
          <Button
            size="sm"
            variant="ghost"
            disabled={update.isPending}
            onClick={() => update.mutate()}
          >
            <RefreshCw
              aria-hidden
              className={`size-3.5 ${update.isPending ? "motion-safe:animate-spin" : ""}`}
            />
            {update.isPending ? "Updating" : "Update now"}
          </Button>
        ) : null}
      </div>
      {update.error ? (
        <ErrorBanner
          error={update.error}
          onRetry={() => update.mutate()}
          onDismiss={() => update.reset()}
        />
      ) : null}
    </div>
  );
}

const KINDS = [
  { key: "input", label: "New input", isNeeded: true },
  { key: "output", label: "Output", isNeeded: true },
  { key: "cache_read", label: "Cache read", isNeeded: false },
  { key: "cache_write", label: "Cache write", isNeeded: false },
  { key: "cache_write_1h", label: "Cache write, one hour", isNeeded: false },
] as const satisfies readonly { key: keyof Rate; label: string; isNeeded: boolean }[];

function SetPriceDialog({ of: model, onClose }: { of: ModelPriceView; onClose: () => void }) {
  const form = useId();
  const save = useSetPriceMutation();
  const [written, setWritten] = useState<Partial<Record<keyof Rate, string>>>(
    model.source === "yours" && model.rate ? { ...model.rate } : {},
  );
  const isReady = KINDS.every(({ key, isNeeded }) => {
    const text = written[key]?.trim();
    return text ? !amountError(text, "money", true) : !isNeeded;
  });
  return (
    <ModalDialog
      open
      dismissDisabled={save.isPending}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={`Price of ${model.model_name}`}
      description="Dollars for a million tokens. A price of the cache you leave empty is the one of the input."
      footer={
        <>
          <Button variant="secondary" disabled={save.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form={form} variant="primary" disabled={!isReady || save.isPending}>
            {save.isPending ? "Saving" : "Save price"}
          </Button>
        </>
      }
    >
      <form
        id={form}
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (!isReady || save.isPending) return;
          const rate = Object.fromEntries(
            KINDS.flatMap(({ key }) => {
              const text = written[key]?.trim();
              return text ? [[key, writeAmount(text, "money")]] : [];
            }),
          );
          save.mutate({ model: model.model, rate }, { onSuccess: onClose });
        }}
      >
        <div className="grid grid-cols-2 gap-3">
          {KINDS.map(({ key, label, isNeeded }) => {
            const text = written[key] ?? "";
            return (
              <AmountInput
                key={key}
                row={model.model_name}
                label={label}
                kind="money"
                value={text}
                placeholder={isNeeded ? "" : "As new input"}
                disabled={save.isPending}
                error={text.trim() ? amountError(text, "money", true) : undefined}
                onChange={(next) => setWritten((old) => ({ ...old, [key]: next }))}
              />
            );
          })}
        </div>
        <p className="text-caption text-ink-muted">
          It is saved in your own configuration, and holds for what runs use from then on.
        </p>
        {save.error ? <ErrorBanner error={save.error} /> : null}
      </form>
    </ModalDialog>
  );
}
