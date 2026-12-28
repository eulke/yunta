import { RefreshCw } from "lucide-react";
import { type ReactNode, useEffect, useId, useState, useSyncExternalStore } from "react";
import { Signed } from "../../components/count/Total";
import {
  EmptyState,
  ErrorBanner,
  LoadingSkeleton,
  MaintenanceNotice,
} from "../../components/StateNotice";
import { Button, type SemanticTone, TonePill } from "../../components/ui";
import { marked } from "../../lib/marks";
import { useActiveProject } from "../../lib/project";
import { useNow } from "../../lib/useNow";
import { hasMinimumRole } from "../../protocol/client";
import type {
  GatewayStatusState,
  LaunchIssueView,
  ProbeStepState,
  ProviderGatewayStatusView,
  ProviderModelsView,
  ProviderProbeResult,
} from "../../protocol/generated";
import {
  useMaintenanceState,
  useProviderProbeMutation,
  useProviders,
} from "../../protocol/queries";
import { Connected } from "../models/connected";
import { knownCli, providerName } from "../models/model";
import { CHECKING, LOOK_FOR_NEW_MODELS, wordsOfProvider } from "../models/modelPicker";
import { ProviderMark } from "../models/ProviderMark";
import { type ProviderList, ProviderLists } from "../models/providerLists";
import { ModelPrices } from "./ModelPrices";
import { YourPlans } from "./YourPlans";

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

/** What one part of the probe came to: its sign, and the word of it for who sees none. */
function Verdict({ of, children }: { of: ProbeStepState; children: ReactNode }) {
  const { mark, word } = marked("ProbeStepState", of);
  return (
    <Signed mark={mark}>
      <span className="sr-only">{word}: </span>
      {children}
    </Signed>
  );
}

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
                  <Verdict of="failed">{line.problem.message}</Verdict>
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
                <Verdict of={step.state}>{step.text}</Verdict>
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

/** What a provider offers, and how much a person can count on it. */
function ProviderModelsBlock({
  list: { byDefault, families, checked, why, ranOut },
}: {
  list: ProviderList;
}) {
  return (
    <div className="space-y-2 border-t border-border-subtle pt-2.5 min-w-0 text-caption">
      <div className="flex flex-wrap items-baseline justify-between gap-x-3">
        <h4 className="font-medium text-ink-primary">Models</h4>
        <span className="text-ink-muted">{checked}</span>
      </div>
      {ranOut ? <p className="text-tone-warning-fg">{ranOut}</p> : null}
      {byDefault ? <p className="text-ink-body">{byDefault}</p> : null}
      {families.length > 0 ? (
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1">
          {families.map(({ name, versions }) => (
            <div key={name} className="contents">
              <dt className="text-ink-muted">{name}</dt>
              <dd className="min-w-0 text-ink-primary break-words">{versions}</dd>
            </div>
          ))}
        </dl>
      ) : null}
      {why ? <p className="text-ink-muted break-words">{why}</p> : null}
    </div>
  );
}

function ProviderHeading({
  id,
  name,
  cli,
}: {
  id: string;
  name: string;
  cli: ProviderModelsView["cli"];
}) {
  return (
    <div className="flex items-center gap-2 min-w-0 text-ink-primary">
      <ProviderMark cli={cli ?? null} />
      <h3 id={id} className="text-title3 truncate">
        {name}
      </h3>
    </div>
  );
}

export function ProvidersPage() {
  const { maintenanceReason, workspaceReady, initQuery } = useMaintenanceState();
  const providersQuery = useProviders(workspaceReady);
  const [lists] = useState(() => new Connected(new ProviderLists()));
  useSyncExternalStore(lists.subscribe, lists.version);
  useEffect(() => {
    if (workspaceReady) lists.ask((model) => model.shown());
  }, [lists, workspaceReady]);
  const now = useNow();
  const { activeProject } = useActiveProject();
  const headingOf = useId();

  const { model } = lists;
  const providers = providersQuery.data ?? [];
  const listed = model.providers();
  const isListing = listed.length === 0 && model.isChecking();
  const others = listed.filter(({ provider }) => providers.every(({ id }) => id !== provider));
  const hasAnyEntries = listed.length > 0 || providers.length > 0;

  return (
    <main className="mx-auto w-full max-w-4xl px-4 py-7 md:px-9 md:py-9 space-y-5">
      <div className="flex flex-wrap items-end justify-between gap-3">
        <div>
          <p className="text-caption font-medium uppercase tracking-wider text-ink-muted">
            Operations
          </p>
          <h1 className="mt-1 text-title1 text-ink-primary">Providers</h1>
          <p className="mt-1 text-body text-ink-muted">
            How much of each plan is used, what your models cost, and the agents Yunta can run here.
          </p>
        </div>
        <div className="flex items-center gap-3">
          <span role="status" className="text-caption text-ink-muted empty:absolute">
            {model.isChecking() ? CHECKING : null}
          </span>
          <Button
            size="sm"
            disabled={!workspaceReady}
            onClick={() => lists.ask((each) => each.lookForNew())}
          >
            <RefreshCw
              aria-hidden
              className={`size-3.5 ${model.isChecking() ? "motion-safe:animate-spin" : ""}`}
            />
            {LOOK_FOR_NEW_MODELS}
          </Button>
        </div>
      </div>

      {maintenanceReason ? (
        <MaintenanceNotice reason={maintenanceReason} />
      ) : (
        <>
          {workspaceReady ? (
            <>
              <YourPlans project={activeProject} now={now} />
              <ModelPrices
                project={activeProject}
                now={now}
                canSetPrice={hasMinimumRole(initQuery.data?.role, "admin")}
              />
            </>
          ) : null}
          <h2 className="pt-2 text-title3 text-ink-primary">Agents</h2>
          {providersQuery.isError ? (
            <ErrorBanner
              error={providersQuery.error}
              onRetry={() => void providersQuery.refetch()}
            />
          ) : null}

          {model.hasFailed() ? (
            <p role="alert" className="text-body text-tone-danger-fg">
              Yunta could not read the models of the providers.
            </p>
          ) : null}

          {!workspaceReady || providersQuery.isLoading || isListing ? (
            <LoadingSkeleton rows={3} label="Loading providers" />
          ) : !hasAnyEntries ? (
            <EmptyState
              title="No providers registered"
              description="Configure a runner provider in your Yunta configuration to run agent sessions."
            />
          ) : (
            <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
              {providers.map((provider) => {
                const view = listed.find((list) => list.provider === provider.id);
                const cli = view ? view.cli : knownCli(provider.id);
                const list = model.of(provider.id, now);
                return (
                  <section
                    key={provider.id}
                    aria-labelledby={`${headingOf}-${provider.id}`}
                    className="min-w-0 rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <ProviderHeading
                        id={`${headingOf}-${provider.id}`}
                        name={view?.provider_name ?? providerName(provider.id, cli ?? null)}
                        cli={cli}
                      />
                      <TonePill tone={provider.issues?.length ? "danger" : "success"}>
                        {wordsOfProvider(provider)}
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

                    {list ? <ProviderModelsBlock list={list} /> : null}
                  </section>
                );
              })}

              {others.map(({ provider, provider_name, cli }) => {
                const list = model.of(provider, now);
                return (
                  <section
                    key={provider}
                    aria-labelledby={`${headingOf}-${provider}`}
                    className="min-w-0 rounded-md border border-border-subtle bg-surface-base p-4 space-y-3"
                  >
                    <ProviderHeading
                      id={`${headingOf}-${provider}`}
                      name={provider_name}
                      cli={cli}
                    />
                    {list ? <ProviderModelsBlock list={list} /> : null}
                  </section>
                );
              })}
            </div>
          )}
        </>
      )}
    </main>
  );
}
