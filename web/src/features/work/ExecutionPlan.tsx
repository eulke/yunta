import { Bot, Lock, RotateCcw } from "lucide-react";
import { type MouseEvent, useId, useState } from "react";
import { Button, TonePill } from "../../components/ui";
import type { ExecutionRunner, PreflightReport } from "../../protocol/generated";
import { useProviderProbeMutation } from "../../protocol/queries";
import { ProbeResultView } from "../admin/ProvidersPage";

type Plan = PreflightReport["execution"];
type Selections = Record<string, string>;

const selectStyle =
  "min-h-11 sm:min-h-9 w-full min-w-0 rounded-md border border-border-default bg-surface-base px-2.5 py-2 text-label text-ink-primary focus-visible:outline-border-focus disabled:opacity-60";

export function staleSelections(plan: Plan, runners: Selections) {
  return Object.entries(runners).some(
    ([path, name]) =>
      !plan?.steps.some((step) => step.path === path && !step.locked) ||
      !plan.choices.some((choice) => choice.name === name && !choice.blocked),
  );
}

function keepInputFocusedUntilPause(event: MouseEvent<HTMLButtonElement>) {
  event.preventDefault();
}

function describe(runner: ExecutionRunner) {
  return [runner.name, runner.provider, runner.model ?? "Automatic", runner.effort]
    .filter(Boolean)
    .join(" · ");
}

function RunnerSelect({
  label,
  value,
  defaults,
  choices,
  mixed,
  disabled,
  choose,
}: {
  label: string;
  value: string;
  defaults: string[];
  choices: ExecutionRunner[];
  mixed?: boolean;
  disabled: boolean;
  choose: (runner: string) => void;
}) {
  const id = useId();
  const [filter, setFilter] = useState("");
  const term = filter.trim().toLowerCase();
  const matches = term ? choices.filter((c) => describe(c).toLowerCase().includes(term)) : choices;
  const selected = choices.find((c) => c.name === value);
  const visible = selected && !matches.includes(selected) ? [selected, ...matches] : matches;
  const current = selected ? describe(selected) : value || defaults.join(", ");
  return (
    <div className="min-w-0 space-y-1">
      {choices.length > 8 ? (
        <input
          type="search"
          aria-label={`Filter ${label.toLowerCase()}`}
          className={selectStyle}
          value={filter}
          placeholder="Find a runner, provider or model"
          disabled={disabled}
          onChange={(e) => setFilter(e.currentTarget.value)}
        />
      ) : null}
      {term && !matches.length ? (
        <div role="status" className="flex flex-wrap items-center gap-2 text-caption">
          No matching runners.
          <Button size="sm" onClick={() => setFilter("")}>
            Clear filter
          </Button>
        </div>
      ) : null}
      <select
        className={selectStyle}
        aria-label={label}
        aria-describedby={`${id}-summary`}
        disabled={disabled}
        value={mixed ? "*" : value}
        onChange={(e) => {
          choose(e.currentTarget.value);
          setFilter("");
        }}
      >
        <option value="">Workflow default</option>
        {mixed ? (
          <option disabled value="*">
            Custom by step
          </option>
        ) : null}
        {value && !selected && !mixed ? (
          <option disabled value={value}>
            {value} · unavailable
          </option>
        ) : null}
        {visible.map((c) => {
          const issue = c.blocked?.message || (c.warning ? "Recent issue" : "");
          const detail = issue ? `${describe(c)} — ${issue}` : describe(c);
          return (
            <option key={c.name} value={c.name} disabled={Boolean(c.blocked)}>
              {!mixed && c.name === value ? c.name : detail}
            </option>
          );
        })}
      </select>
      <p id={`${id}-summary`} className="text-caption text-ink-muted [overflow-wrap:anywhere]">
        {mixed
          ? "Each step keeps its own choice."
          : value
            ? `This run only · ${current}`
            : current
              ? `Workflow default · ${current}`
              : "Each step uses its workflow default."}
      </p>
    </div>
  );
}

function ProviderCheck({
  provider,
  project,
  disabled,
}: {
  provider: string;
  project: string | null;
  disabled: boolean;
}) {
  const probe = useProviderProbeMutation();
  const [confirm, setConfirm] = useState(false);
  const run = (turn: boolean) => {
    setConfirm(false);
    probe.mutate({ provider, ...(project ? { project } : {}), ...(turn ? { turn: true } : {}) });
  };
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" disabled={disabled || probe.isPending} onClick={() => run(false)}>
          Check {provider} setup
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={disabled || probe.isPending}
          aria-expanded={confirm}
          onClick={() => setConfirm(!confirm)}
        >
          Test with one turn
        </Button>
      </div>
      {confirm ? (
        <div className="space-y-2 rounded-md border border-tone-warning-border bg-tone-warning-bg p-3">
          <p className="text-ink-primary">
            Send one test turn to {provider}? It uses tokens and may incur a charge. The provider
            picks its test model. This does not start your run.
          </p>
          <div className="flex flex-wrap gap-2">
            <Button size="sm" disabled={disabled || probe.isPending} onClick={() => run(true)}>
              Send one test turn
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setConfirm(false)}>
              Cancel test
            </Button>
          </div>
        </div>
      ) : null}
      {probe.isPending ? <p role="status">Checking {provider}…</p> : null}
      {probe.error ? (
        <p role="alert" className="text-tone-danger-fg">
          {probe.error.message}
        </p>
      ) : null}
      {probe.data ? (
        <div role="status">
          <ProbeResultView result={probe.data} />
        </div>
      ) : null}
    </div>
  );
}

export function ExecutionPlan({
  plan,
  runners,
  project,
  stale,
  disabled,
  onChange,
  onConfigure,
  onProviders,
  canProbe,
}: {
  plan: Plan;
  runners: Selections;
  project: string | null;
  stale: boolean;
  disabled: boolean;
  onChange: (next: Selections) => void;
  onConfigure: (() => void) | undefined;
  onProviders: () => void;
  canProbe: boolean;
}) {
  const steps = plan?.steps ?? [];
  const choices = plan?.choices ?? [];
  const eligible = steps.filter((step) => !step.locked);
  const single = !plan?.truncated && steps.length === 1 ? eligible[0] : undefined;
  const [filter, setFilter] = useState("");
  const [page, setPage] = useState(0);
  const pageSize = 12;
  const matching = steps.filter((s) => s.path.toLowerCase().includes(filter.toLowerCase()));
  const start = page * pageSize < matching.length ? page * pageSize : 0;
  const changed = Object.keys(runners).length;
  const first = Object.values(runners)[0];
  const mixed = changed > 0 && !eligible.every((step) => runners[step.path] === first);
  const byName = new Map(choices.map((c) => [c.name, c]));
  const label = (name: string) => {
    const choice = byName.get(name);
    return choice ? describe(choice) : `${name} · Automatic`;
  };
  const used = new Map<string, number>();
  for (const step of steps) {
    const names = Object.hasOwn(runners, step.path) ? [runners[step.path]] : step.runners;
    for (const name of names) if (name) used.set(name, (used.get(name) ?? 0) + 1);
  }
  const providers = new Set<string>();
  for (const name of used.keys()) {
    const runner = byName.get(name);
    if (runner && !runner.blocked) providers.add(runner.provider);
  }
  return (
    <section
      aria-label="Run providers"
      className="min-w-0 space-y-3 rounded-lg border border-border-subtle bg-surface-canvas p-3.5 text-label text-ink-body [overflow-wrap:anywhere]"
    >
      <div className="flex flex-wrap items-center gap-2">
        <Bot className="size-4 text-tone-accent-fg" />
        <h3 className="font-semibold text-ink-primary">Providers &amp; models</h3>
        {changed ? (
          <>
            <TonePill tone="accent">This run only</TonePill>
            <Button
              size="sm"
              variant="ghost"
              className="ml-auto"
              disabled={disabled}
              onClick={() => onChange({})}
            >
              <RotateCcw className="size-3.5" />
              Reset choices
            </Button>
          </>
        ) : null}
      </div>
      {stale ? (
        <p role="alert" className="text-tone-danger-fg">
          A step or runner is no longer available. Reset choices or choose a different runner.
        </p>
      ) : null}
      {plan?.truncated ? (
        <p className="text-tone-warning-fg">
          This preview is partial. Adjust individual steps below. Unlisted steps keep their
          defaults.
        </p>
      ) : null}
      {eligible.length && !plan?.truncated ? (
        <div className="min-w-0 space-y-1">
          <span>
            Runner for{" "}
            {single ? (
              <strong>{single.path}</strong>
            ) : (
              `${eligible.length} editable ${eligible.length === 1 ? "step" : "steps"}`
            )}
          </span>
          <RunnerSelect
            label={single ? `Runner for ${single.path}` : "Runner for this run"}
            value={first ?? ""}
            mixed={mixed}
            defaults={single?.runners.map(label) ?? []}
            choices={choices}
            disabled={disabled}
            choose={(runner) =>
              onChange(
                runner ? Object.fromEntries(eligible.map((step) => [step.path, runner])) : {},
              )
            }
          />
        </div>
      ) : null}
      {Array.from(used.keys()).some((name) => !byName.has(name)) ||
      steps.some((step) => !step.runners.length && !Object.hasOwn(runners, step.path)) ? (
        <p className="text-label text-ink-muted">
          Automatic model selection applies when a provider has no named runner.{" "}
          {onConfigure
            ? "Configure runners to add another choice."
            : "Ask an administrator to configure a named runner."}
        </p>
      ) : null}
      <ul className="divide-y divide-border-subtle">
        {Array.from(used, ([name, count]) => {
          const runner = byName.get(name);
          if (single && !runner?.fallback.length && !runner?.warning && !runner?.blocked)
            return null;
          return (
            <li className="space-y-1 py-1.5" key={name}>
              {!single ? (
                <div className="flex flex-wrap justify-between gap-x-2">
                  <span className="font-medium text-ink-primary">{label(name)}</span>
                  <span className="text-ink-muted">
                    {count} {count === 1 ? "step" : "steps"}
                  </span>
                </div>
              ) : null}
              {runner?.fallback.length ? (
                <p className="text-caption text-ink-muted">
                  Fallback → {runner.fallback.map(label).join(" → ")}
                </p>
              ) : null}
              {runner?.blocked ? (
                <p className="text-tone-danger-fg">{runner.blocked.message}</p>
              ) : null}
              {runner?.warning ? <p className="text-tone-warning-fg">{runner.warning}</p> : null}
            </li>
          );
        })}
      </ul>
      {steps.length && !single ? (
        <details className="border-t border-border-subtle pt-2">
          <summary className="cursor-pointer font-medium text-ink-primary">
            {eligible.length ? "Choose by step" : "View assigned runners"}
            {steps.length !== eligible.length ? ` · ${steps.length - eligible.length} locked` : ""}
          </summary>
          {steps.length > pageSize ? (
            <div className="my-2 flex flex-wrap items-center gap-1.5">
              <input
                className={selectStyle}
                type="search"
                placeholder="Find a step"
                aria-label="Find a step"
                value={filter}
                onChange={(e) => {
                  setFilter(e.target.value);
                  setPage(0);
                }}
              />
              <span role="status" className="mr-auto text-caption">
                {matching.length
                  ? `${start + 1}–${Math.min(start + pageSize, matching.length)} of ${matching.length}`
                  : "No matching steps"}
              </span>
              <Button size="sm" disabled={start === 0} onClick={() => setPage(page - 1)}>
                Previous
              </Button>
              <Button
                size="sm"
                disabled={start + pageSize >= matching.length}
                onClick={() => setPage(page + 1)}
              >
                Next
              </Button>
            </div>
          ) : null}
          <ul className="mt-2 max-h-72 divide-y divide-border-subtle overflow-auto">
            {matching.slice(start, start + pageSize).map((step) => (
              <li
                key={step.path}
                className="grid min-w-0 gap-1 py-2 sm:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] sm:items-center sm:gap-2"
              >
                <span className="font-mono text-caption">{step.path}</span>
                {step.locked ? (
                  <div>
                    {step.runners.map(label).join(", ")}
                    <p className="text-caption text-ink-muted">
                      <Lock className="mr-1 inline size-3" />
                      {step.locked}
                    </p>
                  </div>
                ) : (
                  <RunnerSelect
                    label={`Runner for ${step.path}`}
                    choices={choices}
                    defaults={step.runners.map(label)}
                    value={Object.hasOwn(runners, step.path) ? (runners[step.path] ?? "") : ""}
                    disabled={disabled}
                    choose={(runner) => {
                      const next = { ...runners };
                      if (runner) next[step.path] = runner;
                      else delete next[step.path];
                      onChange(next);
                    }}
                  />
                )}
              </li>
            ))}
          </ul>
        </details>
      ) : null}
      <p className="text-caption text-ink-muted">
        {changed ? null : "Choices apply only to this run. "}Readiness checks local setup. It cannot
        confirm provider access or remaining credits.
      </p>
      {canProbe && providers.size ? (
        <details className="space-y-2">
          <summary className="cursor-pointer text-tone-accent-fg max-sm:py-3.5 pointer-coarse:py-3.5">
            Check provider access
          </summary>
          <p className="text-caption text-ink-muted">
            Setup checks inspect the daemon without sending a turn. A live test requires
            confirmation.
          </p>
          {Array.from(providers, (provider) => (
            <ProviderCheck
              key={provider}
              provider={provider}
              project={project}
              disabled={disabled}
            />
          ))}
        </details>
      ) : null}
      <div className="flex flex-wrap items-center gap-2">
        {onConfigure ? (
          <Button
            size="sm"
            disabled={disabled}
            onMouseDown={keepInputFocusedUntilPause}
            onClick={onConfigure}
          >
            Configure runners
          </Button>
        ) : null}
        <Button
          size="sm"
          variant="ghost"
          disabled={disabled}
          onMouseDown={keepInputFocusedUntilPause}
          onClick={onProviders}
        >
          View providers
        </Button>
        <span className="text-caption text-ink-muted">Your draft stays available.</span>
      </div>
    </section>
  );
}
