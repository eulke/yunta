import {
  ArrowLeft,
  ChevronRight,
  CircleCheck,
  Laptop,
  Link2,
  Plug,
  Plus,
  RefreshCw,
  Server,
  Settings,
  X,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Stands } from "../../components/count/Sign";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { type Marked, markedAs } from "../../lib/marks";
import { yuntaClient } from "../../protocol/client";
import type { ConnectorListResult, ConnectorState, ConnectorView } from "../../protocol/generated";
import { ConnectorDetails } from "./ConnectorDetails";
import { CopyLine, disclosureClass, OperatorGuide } from "./Delivery";
import { routeSummary } from "./routes";

const marks = import.meta.glob<string>("../../../../crates/bridge-*/mark.svg", {
  eager: true,
  query: "?url",
  import: "default",
});

// An SVG loaded through an image cannot inherit the surrounding text color.
const drawings = import.meta.glob<string>("../../../../crates/bridge-*/mark.svg", {
  eager: true,
  query: "?raw",
  import: "default",
});

function Mark({ name, large = false }: { name: string; large?: boolean }) {
  const path = `../../../../crates/bridge-${name}/mark.svg`;
  const src = marks[path];
  const ink = drawings[path]?.includes("currentColor")
    ? "[[data-theme=dark]_&]:invert dark:[:root:not([data-theme])_&]:invert"
    : "";
  const size = large ? "size-10 sm:size-11.5" : "size-8 sm:size-10";
  return src ? (
    <img src={src} className={`${size} ${ink} shrink-0 object-contain`} alt="" />
  ) : (
    <Plug className={`${size} text-ink-muted`} aria-hidden />
  );
}

// by hand: what an operator can do with this installation, independently of delivery.
const installation = {
  available: { action: "Install", status: null },
  unavailable: { action: "Review", status: { mark: "needs_you", word: "Unavailable" } },
  external: { action: "Manage", status: { mark: "not_started", word: "Registered" } },
  installed: { action: "Set up", status: { mark: "needs_you", word: "Setup needed" } },
  needs_update: { action: "Review", status: { mark: "needs_you", word: "Update needed" } },
  paused: { action: "Configure", status: { mark: "stopped", word: "Paused" } },
  running: { action: "Configure", status: markedAs("running") },
  stopped: { action: "Review", status: markedAs("stopped") },
} satisfies Record<ConnectorState, { action: string; status: Marked | null }>;

function pendingDelivery(item: ConnectorView) {
  return item.state === "running" && item.settings?.listeners.some((l) => !l.received);
}

/** Match the host's retry interval while the operator waits for a listener or a signed event. */
const DELIVERY_REFRESH_MS = 5_000;

function Status({ item }: { item: ConnectorView }) {
  const status: Marked | null = pendingDelivery(item)
    ? { mark: "needs_you", word: "Delivery pending" }
    : installation[item.state].status;
  return status ? (
    <span className="inline-flex text-caption font-medium text-ink-muted">
      <Stands
        of={{ mark: status.mark, word: status.word.charAt(0).toUpperCase() + status.word.slice(1) }}
      />
    </span>
  ) : null;
}

function hostCaption(host: ConnectorListResult) {
  if (!host.supported) return "Your team installs connectors outside Yunta.";
  if (!host.can_manage)
    return `An admin manages connectors on ${host.remote ? "this server" : "this computer"}.`;
  return host.remote
    ? `Connectors run on the server at ${window.location.host}.`
    : "Connectors run on this computer while it’s awake and online.";
}

function actionFor(item: ConnectorView, host: ConnectorListResult) {
  if (!host.supported) return item.state === "external" ? installation.external.action : "Set up";
  if (!host.can_manage) return item.state === "available" ? "Ask admin" : "View";
  return installation[item.state].action;
}

type Props = { onDirtyChange: (dirty: boolean) => void; onAccounts: () => void };

export function Connectors({ onDirtyChange, onAccounts }: Props) {
  const [host, setHost] = useState<ConnectorListResult>();
  const [error, setError] = useState<unknown>();
  const loading = !host && !error;
  const install = useRef<AbortController | null>(null);
  const [selected, setSelected] = useState<string>();
  const [installing, setInstalling] = useState<string>();
  const [asking, setAsking] = useState<string>();
  const [notice, setNotice] = useState("");
  const heading = useRef<HTMLHeadingElement>(null);
  const returning = useRef<string | null>(null);
  const opener = useRef<HTMLButtonElement>(null);
  useEffect(() => () => install.current?.abort(), []);
  useEffect(() => {
    if (!loading) return;
    const controller = new AbortController();
    const { signal } = controller;
    yuntaClient.call("connector.list", {}, { signal }).then(
      (data) => {
        if (!signal.aborted) setHost(data);
      },
      (failure) => {
        if (!signal.aborted) setError(failure);
      },
    );
    return () => controller.abort();
  }, [loading]);

  const current = host?.items.find(
    (item) => item.description.name === selected && (item.state !== "available" || !host.supported),
  );
  const openName = current?.description.name;
  useEffect(() => {
    if (loading) return;
    if (openName) heading.current?.focus();
    else if (returning.current) (opener.current ?? heading.current)?.focus();
  }, [loading, openName]);

  const waiting = current && (current.state === "stopped" || pendingDelivery(current));
  const revision = current?.settings?.revision;
  useEffect(() => {
    if (!waiting || revision === undefined) return;
    const controller = new AbortController();
    const { signal } = controller;
    let refreshing = false;
    async function refreshDelivery() {
      if (document.hidden || refreshing) return;
      refreshing = true;
      const latest = await yuntaClient
        .call("connector.list", {}, { signal })
        .catch(() => undefined);
      refreshing = false;
      if (signal.aborted || !latest) return;
      const updated = latest.items.find((item) => item.description.name === openName);
      if (!latest.can_manage || updated?.settings?.revision === revision) {
        setHost(latest);
      }
    }
    const timer = window.setInterval(refreshDelivery, DELIVERY_REFRESH_MS);
    window.addEventListener("focus", refreshDelivery);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refreshDelivery);
      controller.abort();
    };
  }, [waiting, openName, revision]);

  function reload(name?: string, message = "") {
    setHost(undefined);
    setSelected(name);
    setNotice(message);
    setError(undefined);
  }
  function back() {
    setNotice("");
    setSelected(undefined);
  }
  async function open(item: ConnectorView) {
    if (install.current) return;
    const { name, title } = item.description;
    setError(undefined);
    setNotice("");
    if (host?.supported && item.state === "available" && !host.can_manage) {
      setAsking(title);
      return;
    }
    returning.current = name;
    if (!host?.supported || item.state !== "available") {
      setSelected(name);
      return;
    }
    setInstalling(name);
    const controller = new AbortController();
    install.current = controller;
    const { signal } = controller;
    try {
      const result = await yuntaClient.call(
        "connector.install",
        {
          name,
          revision: item.settings?.revision ?? 0,
        },
        { signal },
      );
      if (signal.aborted) return;
      if (!result.ok) throw new Error(result.detail || "Yunta could not install this connector.");
      reload(name, `${title} installed.`);
    } catch (failure) {
      if (!signal.aborted) setError(failure);
    } finally {
      install.current = null;
      if (!signal.aborted) setInstalling(undefined);
    }
  }

  const message = notice ? (
    <div
      role="status"
      className="flex items-center gap-2 rounded-sm bg-tone-success-bg py-1 pl-3 pr-1 text-body text-tone-success-fg"
    >
      <CircleCheck className="size-4 shrink-0" aria-hidden />
      {notice}
      <Button
        size="sm"
        variant="ghost"
        aria-label="Dismiss message"
        className="ml-auto"
        onClick={() => {
          setNotice("");
          heading.current?.focus();
        }}
      >
        <X className="size-4" aria-hidden />
      </Button>
    </div>
  ) : null;
  if (!host)
    return (
      <section className="space-y-5">
        <h1>Connectors</h1>
        {error ? (
          <>
            {message}
            <ErrorBanner error={error} onRetry={() => reload(selected, notice)} />
          </>
        ) : (
          <LoadingSkeleton label="Loading connectors" />
        )}
      </section>
    );
  const canManage = host.supported && host.can_manage;
  if (current) {
    const { description, state, settings } = current;
    const manual = !host.supported || state === "external";
    const location = host.remote ? "this server" : "this computer";
    const header = (
      <>
        <div className="flex items-center gap-3 border-b border-border-subtle pb-5 sm:gap-4 sm:pb-6">
          <Mark name={description.name} large />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
              <h1 ref={heading} tabIndex={-1} className="focus:outline-none">
                {description.title}
              </h1>
              <Status item={current} />
            </div>
            <p className="mt-1 text-body text-ink-muted">
              {state === "unavailable"
                ? "Yunta can’t read the saved settings."
                : manual
                  ? "Your team runs this connector outside Yunta."
                  : `Installed on ${location}.`}
              {pendingDelivery(current) ? (
                <>
                  {" "}
                  <a
                    className="text-tone-accent-fg underline underline-offset-2 hover:decoration-2"
                    href="#connector-delivery"
                  >
                    Set up delivery
                  </a>
                </>
              ) : null}
            </p>
          </div>
        </div>
        {message}
      </>
    );
    return (
      <section className="max-w-[46.25rem] space-y-6">
        {!manual && canManage && settings ? (
          <ConnectorDetails
            description={description}
            settings={settings}
            state={state}
            catalog={host.catalog}
            remote={host.remote}
            onBack={back}
            onReload={reload}
            onAccounts={onAccounts}
            onDirtyChange={onDirtyChange}
          >
            {header}
          </ConnectorDetails>
        ) : (
          <>
            <Button variant="ghost" className="-ml-3" onClick={back}>
              <ArrowLeft className="size-4" aria-hidden />
              Connectors
            </Button>
            {header}
            {state === "unavailable" ? (
              <p className="max-w-prose text-body text-ink-body">
                Ask the host administrator to check the connector’s private files and restart Yunta.
                Your other connectors still work.
              </p>
            ) : manual ? (
              <OperatorGuide description={description} registered={state === "external"} />
            ) : (
              <div className="space-y-2 text-body text-ink-muted">
                <p>{description.description}</p>
                <p>
                  {state === "installed"
                    ? "An admin needs to finish setup."
                    : "Only a server admin can make changes."}
                </p>
              </div>
            )}
          </>
        )}
      </section>
    );
  }
  const HostIcon = host.remote ? Server : Laptop;
  const installed = host.items.filter(
    (item) => item.state !== "available" && item.state !== "external",
  );
  const external = host.items.filter((item) => item.state === "external");
  const available = host.items.filter((item) => item.state === "available");
  const groups = [
    { label: "Installed", items: installed },
    { label: "Registered", items: external },
    { label: host.supported ? "Available" : "Setup guides", items: available },
  ];
  return (
    <section className="max-w-[46.25rem] tabular-nums">
      <div className="flex items-center justify-between gap-3">
        <h1 ref={heading} tabIndex={-1} className="focus:outline-none">
          Connectors
        </h1>
        <Button
          size="sm"
          variant="ghost"
          aria-label="Refresh connectors"
          title="Refresh connectors"
          disabled={!!installing}
          onClick={() => reload()}
        >
          <RefreshCw className="size-4 text-ink-muted" aria-hidden />
        </Button>
      </div>
      <p className="mt-2 flex items-start gap-2 text-body text-ink-muted">
        <HostIcon className="mt-0.5 size-4 shrink-0" aria-hidden />
        {hostCaption(host)}
      </p>
      {notice || error ? (
        <div className="mt-5">
          {message}
          {error ? (
            <ErrorBanner
              error={error}
              action={
                <Button size="sm" onClick={() => reload()}>
                  Reload
                </Button>
              }
            />
          ) : null}
        </div>
      ) : null}
      {!host.items.length ? (
        <p className="mt-6 text-body text-ink-muted">This host offers no connectors.</p>
      ) : null}
      {groups.map(({ label, items }) =>
        items.length ? (
          <section key={label} className="mt-6 first-of-type:mt-8">
            <h2 className="border-b border-border-subtle pb-2.5 text-title3 text-ink-primary">
              {label}
            </h2>
            <ul className="divide-y divide-border-subtle">
              {items.map((item) => {
                const { description, state, settings } = item;
                const { name, title } = description;
                const action = actionFor(item, host);
                const pending = installing === name;
                const showRoutes =
                  canManage && settings && Object.keys(settings.policy.routes).length > 0;
                return (
                  <li
                    key={name}
                    className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-2 py-4 min-[541px]:gap-x-4 min-[541px]:py-5"
                  >
                    <Mark name={name} />
                    <div className="min-w-0 max-[540px]:contents">
                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 max-[540px]:flex-col max-[540px]:items-start">
                        <h3 className="text-base font-semibold leading-snug tracking-tight text-ink-primary">
                          {title}
                        </h3>
                        <Status item={item} />
                      </div>
                      <p className="col-[2/-1] text-ink-muted text-label font-normal leading-normal min-[541px]:mt-1 min-[541px]:text-body">
                        {description.description}
                      </p>
                      {showRoutes ? (
                        <p className="col-[2/-1] text-label font-normal text-ink-body min-[541px]:mt-1.5">
                          {routeSummary(description, settings.policy.routes, host.catalog)}
                          {settings.listeners.length && settings.listeners.every((l) => l.received)
                            ? " · Delivery verified"
                            : ""}
                        </p>
                      ) : null}
                    </div>
                    <Button
                      ref={returning.current === name ? opener : null}
                      variant={action === "Install" ? "primary" : "secondary"}
                      size="sm"
                      className="col-start-3 row-start-1 min-w-[5.625rem] sm:min-h-9 sm:min-w-25"
                      aria-label={`${action} ${title}`}
                      aria-busy={pending}
                      disabled={!!installing}
                      onClick={() => void open(item)}
                    >
                      {action === "Install" ? (
                        <Plus className="size-4 max-[359px]:hidden" aria-hidden />
                      ) : state !== "available" ? (
                        <Settings className="size-4 shrink-0" aria-hidden />
                      ) : null}
                      {pending ? "Installing…" : action}
                    </Button>
                  </li>
                );
              })}
            </ul>
          </section>
        ) : null,
      )}
      {canManage && (installed.length || external.length) ? (
        <details className="group border-t border-border-subtle pt-2">
          <summary className={disclosureClass}>
            <ChevronRight className="size-4 group-open:rotate-90" aria-hidden />
            Who can start a run?
          </summary>
          <p className="ml-5 text-label font-normal text-ink-muted">
            People with a linked account can start runs in projects they have access to.
          </p>
          <Button
            variant="ghost"
            size="sm"
            className="ml-2.5 mt-1 text-tone-accent-fg!"
            onClick={onAccounts}
          >
            <Link2 className="size-4" aria-hidden />
            Linked accounts
          </Button>
        </details>
      ) : null}
      {asking ? (
        <ModalDialog
          open
          title="Ask an admin"
          description="Copy this request and send it to your server admin."
          onOpenChange={() => setAsking(undefined)}
          footer={<Button onClick={() => setAsking(undefined)}>Done</Button>}
        >
          <CopyLine
            value={`Please install the ${asking} connector so we can start Yunta runs from ${asking}.`}
            label="request"
          />
        </ModalDialog>
      ) : null}
    </section>
  );
}
