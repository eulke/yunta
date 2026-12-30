import {
  ArrowLeft,
  ChevronRight,
  CircleCheck,
  Laptop,
  Link2,
  Plus,
  RefreshCw,
  Server,
  Settings,
  X,
} from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { counted } from "../../lib/words";
import { yuntaClient } from "../../protocol/client";
import type { ConnectorListResult, ConnectorView } from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";
import { ConnectorDetails } from "./ConnectorDetails";
import { ConnectorMark } from "./ConnectorMark";
import { CopyLine, disclosureClass, OperatorGuide } from "./Delivery";
import { routeSummary } from "./routes";
import { actionFor, pendingDelivery, Status } from "./Status";

function publisherId(item: ConnectorView) {
  return item.publisher ? `connector-publisher-${item.description.name}` : undefined;
}

function Publisher({ item }: { item: ConnectorView }) {
  if (!item.publisher) return null;
  return (
    <span id={publisherId(item)} className="text-label font-normal text-ink-muted">
      Published by {item.publisher}
    </span>
  );
}

/** Match the host's retry interval while the operator waits for a signed event. */
const DELIVERY_REFRESH_MS = 5_000;

function hostCaption(host: ConnectorListResult) {
  if (!host.supported) return "Your team installs connectors outside Yunta.";
  return host.remote
    ? `Connectors run on the server at ${window.location.host}.`
    : "Connectors run on this computer while it’s awake and online.";
}

async function list(organization: string | undefined, signal: AbortSignal) {
  const host = await yuntaClient.call("connector.list", organization ? { organization } : {}, {
    signal,
  });
  return {
    ...host,
    items: host.items.map((item) => ({
      ...item,
      connections: item.connections.filter(({ permissions }) =>
        Object.values(permissions).some(Boolean),
      ),
    })),
  };
}

type Selection = { name: string; connection?: string | undefined };
type Props = {
  projectSettings?: { project: string; link: ReactNode };
  pullRequestsLink?: ReactNode;
  initialOrganization?: string | undefined;
  onOrganizationChange?: (organization: string | undefined) => void;
  onDirtyChange: (dirty: boolean) => void;
  onAccounts: () => void;
};

type Notice = string | { installed: string };

export function Connectors({
  projectSettings,
  onDirtyChange,
  onAccounts,
  pullRequestsLink,
  initialOrganization,
  onOrganizationChange,
}: Props) {
  const [host, setHost] = useState<ConnectorListResult>();
  const [error, setError] = useState<unknown>();
  const loading = !host && !error;
  const install = useRef<AbortController | null>(null);
  const [selected, setSelected] = useState<Selection>();
  const [organization, setOrganization] = useState(initialOrganization);
  const [standalone, setStandalone] = useState<boolean>();
  const [installing, setInstalling] = useState<string>();
  const [asking, setAsking] = useState<string>();
  const [notice, setNotice] = useState<Notice>("");
  const heading = useRef<HTMLHeadingElement>(null);
  const returning = useRef<string | null>(null);
  const opener = useRef<HTMLButtonElement>(null);
  useEffect(() => () => install.current?.abort(), []);
  useEffect(() => {
    if (!loading) return;
    const controller = new AbortController();
    const { signal } = controller;
    list(organization, signal).then(
      (data) => {
        if (signal.aborted) return;
        if (organization && data.organization !== organization) {
          setError(new Error("This organization’s connectors are unavailable."));
          return;
        }
        if (!organization) setStandalone(!data.organization);
        else if (data.can_install) setStandalone(true);
        setHost(data);
      },
      (failure) => {
        if (!signal.aborted) setError(failure);
      },
    );
    return () => controller.abort();
  }, [loading, organization]);

  // A delegate can have both organization and standalone connections. Only the default
  // catalog tells which one opens without an organization in the URL.
  const checkDefault = Boolean(host) && standalone === undefined;
  useEffect(() => {
    if (!checkDefault) return;
    const controller = new AbortController();
    const { signal } = controller;
    void list(undefined, signal).then(
      (data) => {
        if (!signal.aborted) setStandalone(!data.organization);
      },
      () => {
        if (!signal.aborted) setStandalone(false);
      },
    );
    return () => controller.abort();
  }, [checkDefault]);

  const current = host?.items.find(
    (item) =>
      item.description.name === selected?.name && (item.state !== "available" || !host.supported),
  );
  const openName = current?.description.name;
  const connectionId = selected?.connection ?? current?.connections[0]?.id;
  const account = current?.connections.find(({ id }) => id === connectionId);
  const scope = host?.organization ?? undefined;
  useEffect(() => {
    if (loading) return;
    if (!account && openName) heading.current?.focus();
    else if (!openName && returning.current) (opener.current ?? heading.current)?.focus();
  }, [loading, openName, account]);

  const waiting = account && (account.state === "stopped" || pendingDelivery(account));
  const revision = account?.revision;
  const programRevision = current?.revision;
  useEffect(() => {
    if (!waiting || revision === undefined) return;
    const controller = new AbortController();
    const { signal } = controller;
    let refreshing = false;
    async function refreshDelivery() {
      if (document.hidden || refreshing) return;
      refreshing = true;
      const latest = await list(scope, signal).catch(() => undefined);
      refreshing = false;
      if (signal.aborted || !latest || (latest.organization ?? undefined) !== scope) return;
      const updated = latest.items.find((item) => item.description.name === openName);
      const refreshed = updated?.connections.find(({ id }) => id === connectionId);
      if (updated?.revision === programRevision && refreshed?.revision === revision) {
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
  }, [waiting, openName, connectionId, revision, programRevision, scope]);

  function reload(
    name?: string,
    message: Notice = "",
    connection?: string,
    nextOrg: string | null | undefined = scope ?? organization,
  ) {
    setHost(undefined);
    setOrganization(nextOrg || undefined);
    setSelected(name ? { name, connection } : undefined);
    setNotice(message);
    setError(undefined);
  }
  function changeOrganization(id?: string) {
    if (onOrganizationChange) onOrganizationChange(id || undefined);
    else reload(undefined, "", undefined, id || null);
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
    if (host?.supported && item.state === "available" && !host.can_install) {
      setAsking(title);
      return;
    }
    returning.current = name;
    if (!host?.supported || item.state !== "available") {
      setSelected({ name, connection: item.connections[0]?.id });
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
          revision: item.revision,
        },
        { signal },
      );
      if (signal.aborted) return;
      if (!result.ok) throw new Error(result.detail || "Yunta could not install this connector.");
      reload(name, { installed: title });
    } catch (failure) {
      if (!signal.aborted) setError(failure);
    } finally {
      install.current = null;
      if (!signal.aborted) setInstalling(undefined);
    }
  }

  const text =
    typeof notice === "string" ? notice : current ? "" : `${notice.installed} installed.`;
  const message = text ? (
    <div
      role="status"
      className="flex items-center gap-2 rounded-sm bg-tone-success-bg py-1 pl-3 pr-1 text-body text-tone-success-fg"
    >
      <CircleCheck className="size-4 shrink-0" aria-hidden />
      {text}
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
            {pullRequestsLink}
            <ErrorBanner
              error={error}
              onRetry={() => reload(selected?.name, notice, selected?.connection)}
            />
            {organization ? (
              <Button size="sm" variant="ghost" onClick={() => changeOrganization()}>
                Back to available connectors
              </Button>
            ) : null}
          </>
        ) : (
          <LoadingSkeleton label="Loading connectors" />
        )}
      </section>
    );
  const orgName = host.organizations.find(({ id }) => id === scope)?.name;
  const chooseOrganization = host.organizations.length > (standalone ? 0 : 1);
  if (current) {
    const { description, state } = current;
    const managedExternally = !host.supported || state === "external";
    const location = host.remote ? "this server" : "this computer";
    const header = (
      <>
        <div className="flex items-center gap-3 border-b border-border-subtle pb-5 sm:gap-4 sm:pb-6">
          <ConnectorMark {...current.description} publisher={current.publisher} size="large" />
          <div className="min-w-0">
            <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
              <h1
                ref={heading}
                tabIndex={-1}
                aria-describedby={publisherId(current)}
                className="focus:outline-none"
              >
                {description.title}
              </h1>
              <Publisher item={current} />
              {state !== "installed" ? <Status state={state} /> : null}
            </div>
            <p className="mt-1 text-body text-ink-muted" role="status">
              {state === "unavailable"
                ? "Yunta can’t read the saved settings."
                : managedExternally
                  ? "Your team runs this connector outside Yunta."
                  : `Installed on ${location}${orgName ? ` · ${orgName}` : "."}`}
            </p>
          </div>
        </div>
        {account?.state === "awaiting_approval" ? null : message}
      </>
    );
    return (
      <section className="min-w-0 max-w-[46.25rem] space-y-6 [overflow-wrap:anywhere]">
        {!managedExternally && state !== "unavailable" ? (
          <ConnectorDetails
            key={JSON.stringify([scope, openName, connectionId])}
            item={current}
            host={host}
            account={account}
            connectionId={connectionId}
            projectLink={
              projectSettings &&
              host.catalog.targets.some((target) => target.project === projectSettings.project)
                ? projectSettings.link
                : null
            }
            onSelect={(connection) => {
              setNotice("");
              setSelected({ name: description.name, connection });
            }}
            onBack={back}
            onReload={reload}
            onAccounts={onAccounts}
            onDirtyChange={(dirty) => {
              if (dirty) setNotice("");
              onDirtyChange(dirty);
            }}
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
            ) : (
              <OperatorGuide description={description} registered={state === "external"} />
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
      {pullRequestsLink}
      {chooseOrganization ? (
        <label className={`${FORM_LABEL_CLASS} mt-4 max-w-[24rem]`}>
          <span className="block">Organization</span>
          <select
            className={`${FORM_FIELD_CLASS} min-h-10 pointer-coarse:min-h-11 pointer-coarse:text-base`}
            value={scope ?? ""}
            disabled={!!installing}
            onChange={(event) => changeOrganization(event.target.value)}
          >
            {standalone ? <option value="">Standalone projects</option> : null}
            {host.organizations.map(({ id, name }) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </select>
        </label>
      ) : orgName ? (
        <p className="mt-2 text-label text-ink-muted">{orgName}</p>
      ) : null}
      {text || error ? (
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
                const { description, state, connections } = item;
                const { name, title } = description;
                const action = actionFor(item, host);
                const pending = installing === name;
                const single = connections.length === 1 ? connections[0] : undefined;
                return (
                  <li
                    key={name}
                    className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-2 py-4 min-[541px]:gap-x-4 min-[541px]:py-5"
                  >
                    <ConnectorMark {...item.description} publisher={item.publisher} />
                    <div className="min-w-0 [overflow-wrap:anywhere] max-[540px]:contents">
                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 max-[540px]:flex-col max-[540px]:items-start">
                        <h3 className="text-base font-semibold leading-snug tracking-tight text-ink-primary">
                          {title}
                        </h3>
                        <Publisher item={item} />
                        <Status state={state === "installed" && single ? single.state : state} />
                      </div>
                      <p className="col-[2/-1] text-ink-muted text-label font-normal leading-normal min-[541px]:mt-1 min-[541px]:text-body">
                        {description.description}
                      </p>
                      {connections.length ? (
                        <p className="col-[2/-1] text-label font-normal text-ink-body min-[541px]:mt-1.5">
                          {single ? (
                            <>
                              {single.account}
                              {Object.keys(single.policy.routes).length
                                ? ` · ${routeSummary(description, single.policy.routes, host.catalog)}`
                                : ""}
                              {single.listeners.length &&
                              single.listeners.every((listener) => listener.received)
                                ? " · Webhook verified"
                                : ""}
                            </>
                          ) : (
                            counted(connections.length, "connection", "connections")
                          )}
                        </p>
                      ) : null}
                    </div>
                    <Button
                      ref={returning.current === name ? opener : null}
                      variant={action === "Install" ? "primary" : "secondary"}
                      size="sm"
                      className="col-start-3 row-start-1 min-w-[5.625rem] sm:min-h-9 sm:min-w-25"
                      aria-label={`${action} ${title}`}
                      aria-describedby={publisherId(item)}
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
      {host.supported && (installed.length || external.length) ? (
        <details className="group border-t border-border-subtle pt-2">
          <summary className={disclosureClass}>
            <ChevronRight className="size-4 group-open:rotate-90" aria-hidden />
            Who can start a run?
          </summary>
          <p className="ml-5 text-label font-normal text-ink-muted">
            People need a linked account, access to this connection and permission to run the
            project.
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
          description="Copy this request and send it to the host administrator."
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
