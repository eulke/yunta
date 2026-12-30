import { ArrowLeft, ChevronRight, Link2, Plus, RefreshCw, Trash2 } from "lucide-react";
import { type ReactNode, useEffect, useEffectEvent, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { presentError } from "../../lib/presentError";
import { isTypingOrDialogOpen } from "../../lib/ui-helpers";
import { yuntaClient } from "../../protocol/client";
import type {
  AckResult,
  ConnectorAccess,
  ConnectorAction,
  ConnectorListResult,
  ConnectorSettings,
  ConnectorView,
} from "../../protocol/generated";
import { LinkAccountModal } from "../organizations/LinkedAccounts";
import { FORM_FIELD_CLASS } from "../workspace/workspaceForms";
import { Access, AccessReview } from "./Access";
import { Authorization } from "./Authorization";
import { CopyLine, Delivery, disclosureClass, OtherHost } from "./Delivery";
import { Options } from "./Options";
import { Routing } from "./Routing";
import { sameRoutes, unavailableDestinations } from "./routes";
import { pendingDelivery, Status } from "./Status";

type Screen = "links" | "new" | "rotate" | "access";
type Change = "update" | "remove" | "configure" | ConnectorAction | { access: ConnectorAccess };
type Confirmation = "back" | "reload" | "remove" | "revoke" | { select: string };

export function ConnectorDetails({
  item,
  host,
  account,
  connectionId,
  projectLink,
  onSelect,
  onBack,
  onReload,
  onAccounts,
  onDirtyChange,
  children,
}: {
  item: ConnectorView;
  host: ConnectorListResult;
  account: ConnectorSettings | undefined;
  connectionId: string | undefined;
  projectLink: ReactNode;
  onSelect: (id: string) => void;
  onBack: () => void;
  onReload: (
    name?: string,
    message?: string,
    connection?: string,
    organization?: string | null,
  ) => void;
  onAccounts: () => void;
  onDirtyChange: (dirty: boolean) => void;
  children: ReactNode;
}) {
  const { description, connections } = item;
  const missing = !!connectionId && !account;
  const { title, name, options: definitions = [] } = description;
  const { catalog, remote } = host;
  const [screen, setScreen] = useState<Screen>("links");
  const [changed, setChanged] = useState(false);
  const [routes, setRoutes] = useState(account?.policy.routes ?? {});
  const [preferences, setPreferences] = useState(account?.options ?? {});
  const [pending, setPending] = useState<Exclude<Change, object> | "authorize" | "access">();
  const [confirm, setConfirm] = useState<Confirmation>();
  const [linking, setLinking] = useState<"open" | "linked">();
  const [failure, setFailure] = useState<unknown>();
  const request = useRef<AbortController | null>(null);
  const alert = useRef<HTMLDivElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const busy = !!pending;
  const stale = !!failure && presentError(failure).technical.code === "conflict";
  const locked = item.state === "locked" || host.store === "Unavailable";
  const permitted = !locked && item.allowed;
  const canConnect = permitted && host.can_manage;
  const canChange = !!account && account.state !== "revoking" && !account.permissions.approve;
  const canEditRoutes = canChange && item.allowed && account.permissions.edit_routes;
  const canEditOptions = canChange && item.allowed && account.permissions.manage;
  const showRoutes = canEditRoutes || (account && Object.keys(account.policy.routes).length > 0);
  const routesChanged = canEditRoutes && !sameRoutes(account.policy.routes, routes);
  const optionsChanged =
    canEditOptions && definitions.some(({ key }) => preferences[key] !== account.options?.[key]);
  const dirty = changed || routesChanged || optionsChanged;
  const editableAccess = canChange && account.permissions.delegate && account.access;
  const unavailable = unavailableDestinations(routes, catalog, host.allows_all);
  const sourceIds = new Set(account?.policy.sources.map((source) => source.id));
  const missingSource = Object.keys(routes).some((id) => !sourceIds.has(id));
  const disabled = busy || stale;
  const blocked = disabled || dirty;

  const clearDirty = useEffectEvent(() => onDirtyChange(false));
  useEffect(() => {
    onDirtyChange(dirty || busy);
  }, [onDirtyChange, dirty, busy]);
  useEffect(
    () => () => {
      request.current?.abort();
      clearDirty();
    },
    [],
  );
  useEffect(() => {
    if (failure) alert.current?.focus();
  }, [failure]);
  useEffect(() => {
    if (screen === "links") heading.current?.focus();
  }, [screen]);
  useEffect(() => {
    function handleEscape(event: KeyboardEvent) {
      if (
        event.key !== "Escape" ||
        event.defaultPrevented ||
        busy ||
        confirm ||
        isTypingOrDialogOpen(event.target)
      )
        return;
      event.preventDefault();
      if (dirty) setConfirm("back");
      else if (screen !== "links") setScreen("links");
      else onBack();
    }
    document.addEventListener("keydown", handleEscape);
    return () => document.removeEventListener("keydown", handleEscape);
  }, [busy, confirm, dirty, screen, onBack]);

  async function perform(change: Change) {
    if (request.current || disabled) return;
    const controller = new AbortController();
    request.current = controller;
    const options = { signal: controller.signal };
    const action = typeof change === "object" ? "access" : change;
    setPending(action);
    setFailure(undefined);
    try {
      let result: AckResult | undefined;
      const program = { name, revision: item.revision };
      if (change === "update")
        result = await yuntaClient.call("connector.install", program, options);
      else if (change === "remove")
        result = await yuntaClient.call("connector.remove", program, options);
      else if (account) {
        const target = { connection: account.id, revision: account.revision };
        if (change === "configure")
          result = await yuntaClient.call(
            "connector.configure",
            {
              ...target,
              ...(routesChanged && { routes }),
              ...(optionsChanged && { options: preferences }),
            },
            options,
          );
        else if (typeof change === "object")
          result = await yuntaClient.call(
            "connector.access",
            { ...target, access: change.access },
            options,
          );
        else
          result = await yuntaClient.call(
            "connector.control",
            { ...target, action: change },
            options,
          );
      }
      if (!result || controller.signal.aborted) return;
      if (!result.ok) throw new Error(result.detail || "Yunta could not apply this change.");
      const notices = {
        remove: `${title} uninstalled.`,
        update: `${title} updated.`,
        configure: optionsChanged ? "Settings saved." : "Links saved.",
        access: "Connection access saved.",
        refresh: "Sources refreshed.",
        suspend: "Connection suspended.",
        resume: "Connection resumed.",
        revoke: "Connection revoked.",
        approve: "Connection approved.",
        reject: "Connection rejected.",
      };
      const reviewOnly =
        (action === "approve" || action === "reject") &&
        account &&
        !account.permissions.manage &&
        !account.permissions.edit_routes &&
        !account.permissions.rotate &&
        !account.permissions.delegate;
      // Deciding the last request or revoking the last grant can end access to this organization.
      const leaveScope =
        (reviewOnly || action === "revoke") &&
        !host.can_manage &&
        !host.items.some((item) => item.connections.some(({ id }) => id !== account?.id));
      onReload(
        action === "remove" || reviewOnly || leaveScope ? undefined : name,
        notices[action],
        reviewOnly || action === "revoke" ? undefined : account?.id,
        leaveScope ? null : undefined,
      );
    } catch (error) {
      if (controller.signal.aborted) return;
      setFailure(error);
      setConfirm(undefined);
    } finally {
      if (!controller.signal.aborted) {
        request.current = null;
        setPending(undefined);
      }
    }
  }

  function cancelEdit() {
    setChanged(false);
    setFailure(undefined);
    setScreen("links");
  }
  const reload = () => (dirty ? setConfirm("reload") : onReload(name, "", connectionId));
  const goBack = () => (dirty ? setConfirm("back") : onBack());
  const authorizing =
    screen === "rotate" || screen === "new" || (!account && !missing && canConnect);
  const removing = confirm === "remove";
  const revoking = confirm === "revoke";
  const uninstall = `Uninstall ${title}`;
  return (
    <>
      <div className="-mt-2 flex items-center justify-between gap-2">
        <Button
          variant="ghost"
          size="sm"
          className="-ml-2.5 text-ink-muted"
          disabled={busy}
          onClick={goBack}
        >
          <ArrowLeft className="size-4" aria-hidden />
          Connectors
        </Button>
        <Button
          variant="ghost"
          size="sm"
          disabled={busy}
          onClick={reload}
          title="Reload settings and webhook status"
        >
          <RefreshCw className="size-3.5" aria-hidden />
          Reload
        </Button>
      </div>
      {children}
      {failure ? (
        <div ref={alert} tabIndex={-1} className="focus:outline-none">
          <ErrorBanner
            error={failure}
            action={
              <Button size="sm" onClick={reload}>
                Reload settings
              </Button>
            }
          />
        </div>
      ) : null}
      {locked ? (
        <p role="alert" className="text-body text-tone-warning-fg">
          {item.state === "locked"
            ? "Ask the host administrator to unlock the credential store, then reload."
            : "The credential store is unavailable. Ask the host administrator to configure or unlock it, then reload."}
        </p>
      ) : !item.allowed ? (
        <p className="text-body text-ink-muted">
          Your organization’s policy restricts this connector or credential store. Contact an
          administrator.
        </p>
      ) : null}
      {item.state === "needs_update" ? (
        <div className="space-y-3">
          {host.can_install ? (
            <>
              <p>
                Update {title} to use it with this installation of Yunta. Your settings stay in
                place.
              </p>
              <Button variant="primary" disabled={blocked} onClick={() => void perform("update")}>
                {pending === "update" ? "Updating…" : `Update ${title}`}
              </Button>
            </>
          ) : (
            <p>Ask a host administrator to update {title}.</p>
          )}
        </div>
      ) : authorizing ? (
        description.consent && !host.consent_redirect ? (
          <div className="space-y-3">
            <p className="text-body text-ink-body">
              Ask the host administrator to configure a public HTTPS URL for {title}, then reload.
            </p>
            {account ? <Button onClick={cancelEdit}>Cancel</Button> : null}
          </div>
        ) : (
          <Authorization
            item={item}
            host={host}
            account={screen === "rotate" ? account : undefined}
            disabled={disabled}
            connecting={pending === "authorize"}
            onBusy={(active) => setPending(active ? "authorize" : undefined)}
            onDirtyChange={setChanged}
            onConnected={(id) =>
              onReload(
                name,
                screen === "rotate" ? "Credentials replaced." : `${title} connected.`,
                id,
              )
            }
            onCancel={cancelEdit}
            onError={setFailure}
          />
        )
      ) : screen === "access" && editableAccess ? (
        <Access
          access={account.proposed_access ?? editableAccess}
          account={account.account}
          requiresApproval={host.requires_approval || account.state === "awaiting_approval"}
          changed={changed}
          disabled={disabled}
          saving={pending === "access"}
          onDirtyChange={setChanged}
          onSave={(access) => void perform({ access })}
          onCancel={cancelEdit}
        />
      ) : (
        <>
          {missing ? (
            <p role="alert" className="text-body text-tone-warning-fg">
              This connection is no longer available. Choose another connection or reload.
            </p>
          ) : null}
          {connections.length > 1 || (missing && connections.length) ? (
            <label className="block space-y-1 text-label text-ink-primary">
              <span className="block">Connection</span>
              <select
                value={account?.id ?? ""}
                disabled={busy}
                className={`${FORM_FIELD_CLASS} min-h-10 max-w-[24rem] pointer-coarse:min-h-11 pointer-coarse:text-base`}
                onChange={(event) =>
                  dirty ? setConfirm({ select: event.target.value }) : onSelect(event.target.value)
                }
              >
                {missing ? (
                  <option value="" disabled>
                    Choose a connection
                  </option>
                ) : null}
                {connections.map((c) => (
                  <option key={c.id} value={c.id}>
                    {c.account}
                  </option>
                ))}
              </select>
            </label>
          ) : null}
          {account ? (
            <>
              <section className="space-y-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
                    <h2
                      ref={heading}
                      tabIndex={-1}
                      className="text-title2 text-ink-primary focus:outline-none"
                    >
                      {account.account}
                    </h2>
                    <Status state={account.state} />
                  </div>
                  {canConnect ? (
                    <Button size="sm" disabled={blocked} onClick={() => setScreen("new")}>
                      <Plus className="size-4" aria-hidden /> Connect another
                    </Button>
                  ) : null}
                </div>
                {account.state === "awaiting_approval" ? (
                  <div className="space-y-3 text-body text-ink-body">
                    <p>
                      {account.requested_by
                        ? `Requested by ${account.requested_by}.`
                        : "An approver needs to review this connection."}
                    </p>
                    {account.proposed_delivery && (
                      <p className="[overflow-wrap:anywhere]">
                        Allow <strong>{account.proposed_delivery.project}</strong> to publish, track
                        and merge pull requests for{" "}
                        <strong>{account.proposed_delivery.repository}</strong> with this account,
                        subject to workflow permissions.
                      </p>
                    )}
                    {account.proposed_access ? (
                      account.access ? (
                        <AccessReview current={account.access} proposed={account.proposed_access} />
                      ) : (
                        <p role="alert" className="text-tone-warning-fg">
                          Reload settings to compare current and proposed access.
                        </p>
                      )
                    ) : null}
                    <p className="text-label font-normal text-ink-muted">
                      Requests pause during review. Changes take effect only after approval.
                    </p>
                    {account.permissions.approve ? (
                      <div className="flex flex-wrap gap-2">
                        <Button disabled={blocked} size="sm" onClick={() => void perform("reject")}>
                          Reject
                        </Button>
                        <Button
                          disabled={
                            blocked || !permitted || (!!account.proposed_access && !account.access)
                          }
                          size="sm"
                          variant="primary"
                          onClick={() => void perform("approve")}
                        >
                          Approve
                        </Button>
                      </div>
                    ) : null}
                  </div>
                ) : account.state === "locked" && !locked ? (
                  <p className="text-body text-tone-warning-fg">
                    Ask an administrator to unlock {host.store}, then reload. Requests are paused.
                  </p>
                ) : account.state === "reconnect" ? (
                  <p className="text-body text-tone-warning-fg">
                    {account.permissions.rotate
                      ? "Replace the credentials for this account to restore access."
                      : "Ask a credential manager to reconnect this account."}
                  </p>
                ) : account.state === "revoking" ? (
                  <p className="text-body text-ink-muted">
                    Requests are blocked while Yunta removes access. Reload to check progress.
                  </p>
                ) : account.state === "stopped" ? (
                  <p className="text-body text-tone-warning-fg">
                    Yunta retries webhook setup automatically. Check the addresses below.
                  </p>
                ) : null}
                {pendingDelivery(account) ? (
                  <a
                    className="inline-block text-label text-tone-accent-fg underline underline-offset-2 hover:decoration-2"
                    href="#connector-webhooks"
                  >
                    Set up webhooks
                  </a>
                ) : null}
                <div className="flex flex-wrap items-center gap-2">
                  {canEditRoutes &&
                  permitted &&
                  account.state !== "locked" &&
                  account.state !== "reconnect" ? (
                    <Button disabled={blocked} size="sm" onClick={() => void perform("refresh")}>
                      <RefreshCw className="size-3.5" aria-hidden />
                      {pending === "refresh" ? "Refreshing…" : `Refresh ${description.sources}`}
                    </Button>
                  ) : null}
                  {canChange && account.permissions.rotate && permitted ? (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={blocked}
                      onClick={() => setScreen("rotate")}
                    >
                      Change credentials
                    </Button>
                  ) : null}
                  {editableAccess ? (
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={blocked}
                      onClick={() => setScreen("access")}
                    >
                      Connection access
                    </Button>
                  ) : null}
                </div>
              </section>
              {showRoutes || definitions.length ? (
                <fieldset
                  disabled={disabled}
                  className="min-w-0 space-y-5 border-t border-border-subtle pt-5"
                >
                  {missingSource ? (
                    <p role="alert" className="text-body text-tone-warning-fg">
                      This account can’t access every linked {description.source}. Check access or
                      remove the unavailable links before saving.
                    </p>
                  ) : null}
                  {unavailable.size ? (
                    <p role="alert" className="text-body text-tone-warning-fg">
                      Some destinations are unavailable. Edit the affected links or remove them
                      before saving.
                    </p>
                  ) : null}
                  {showRoutes ? (
                    <Routing
                      description={description}
                      host={host}
                      routes={routes}
                      saved={account.policy}
                      projectLink={projectLink}
                      unavailable={unavailable}
                      onChange={canEditRoutes ? setRoutes : undefined}
                    />
                  ) : null}
                  {definitions.length ? (
                    <Options
                      options={definitions}
                      values={preferences}
                      onChange={canEditOptions ? setPreferences : undefined}
                    />
                  ) : null}
                  {routesChanged || optionsChanged ? (
                    <div className="flex flex-wrap items-center gap-3">
                      <Button
                        variant="primary"
                        disabled={routesChanged && (missingSource || !!unavailable.size)}
                        aria-busy={pending === "configure"}
                        onClick={() => void perform("configure")}
                      >
                        {pending === "configure" ? "Saving…" : "Save changes"}
                      </Button>
                      {host.requires_approval ? (
                        <p className="text-label text-ink-muted">
                          {optionsChanged
                            ? "An approver must review these changes."
                            : "An approver must review link changes."}
                        </p>
                      ) : null}
                    </div>
                  ) : null}
                </fieldset>
              ) : null}
              <Delivery description={description} settings={account} remote={remote} />
              <div className="space-y-2 border-t border-border-subtle pt-3">
                <div className="flex flex-wrap items-center gap-x-2">
                  {host.can_install && account.state !== "revoking" ? (
                    <Button size="sm" disabled={disabled} onClick={() => setLinking("open")}>
                      <Plus className="size-4" aria-hidden /> Link account
                    </Button>
                  ) : null}
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={busy}
                    className="text-tone-accent-fg!"
                    onClick={onAccounts}
                  >
                    <Link2 className="size-4" aria-hidden /> Linked accounts
                  </Button>
                  {linking === "linked" ? (
                    <span role="status" className="text-label text-tone-success-fg">
                      Account linked.
                    </span>
                  ) : null}
                </div>
                {linking === "open" && host.can_install && account.state !== "revoking" ? (
                  <LinkAccountModal
                    connection={{ id: account.id, title: `${title} · ${account.account}` }}
                    onLinked={() => setLinking("linked")}
                    onClose={() => setLinking(undefined)}
                  />
                ) : null}
                <details className="group space-y-2">
                  <summary className={disclosureClass}>
                    <ChevronRight className="size-4 group-open:rotate-90" aria-hidden /> Connection
                    details
                  </summary>
                  <p className="text-label text-ink-body">Connection ID</p>
                  <CopyLine value={account.id} label="connection ID" />
                  <p className="text-label text-ink-muted">
                    Credential store: {host.store}
                    {account.authorized_at_ms
                      ? ` · Authorized ${new Date(account.authorized_at_ms).toLocaleString()}`
                      : null}
                    {account.expires_at_ms
                      ? ` · Token expires ${new Date(account.expires_at_ms).toLocaleString()}`
                      : null}
                  </p>
                </details>
                {!remote ? <OtherHost description={description} /> : null}
              </div>
              {account.permissions.manage && account.state !== "revoking" ? (
                <footer className="flex flex-wrap gap-2 border-t border-border-subtle pt-3">
                  {account.state === "suspended" ? (
                    <Button
                      size="sm"
                      disabled={blocked || !permitted}
                      onClick={() => void perform("resume")}
                    >
                      Resume
                    </Button>
                  ) : (
                    <Button size="sm" disabled={blocked} onClick={() => void perform("suspend")}>
                      Suspend
                    </Button>
                  )}
                  <Button
                    size="sm"
                    variant="ghost"
                    className="text-tone-danger-fg!"
                    disabled={blocked}
                    onClick={() => setConfirm("revoke")}
                  >
                    Revoke connection
                  </Button>
                </footer>
              ) : null}
            </>
          ) : !missing && permitted ? (
            <p className="text-body text-ink-muted">
              Ask an administrator to connect an account or grant you access.
            </p>
          ) : null}
        </>
      )}
      {host.can_install && item.can_remove ? (
        <footer className="border-t border-border-subtle pt-3">
          <Button
            size="sm"
            variant="ghost"
            className="-ml-2.5 text-tone-danger-fg!"
            disabled={blocked}
            onClick={() => setConfirm("remove")}
          >
            <Trash2 className="size-4" aria-hidden />
            {uninstall}
          </Button>
        </footer>
      ) : null}
      {confirm ? (
        <ConfirmModal
          open
          onOpenChange={() => setConfirm(undefined)}
          title={
            removing
              ? `${uninstall}?`
              : revoking
                ? "Revoke connection?"
                : "Discard unsaved changes?"
          }
          description={
            removing
              ? `This removes the ${title} program ${remote ? "for everyone on this server" : "from this computer"}. Run history and linked accounts stay in Yunta.`
              : revoking
                ? `This stops requests and removes Yunta’s access to ${account?.account}. The ${title} program stays installed. Other connections keep working.`
                : confirm === "reload"
                  ? "Reloading replaces your changes with the saved settings."
                  : "Your saved settings stay the same."
          }
          confirmLabel={
            removing
              ? uninstall
              : revoking
                ? "Revoke connection"
                : confirm === "reload"
                  ? "Discard and reload"
                  : "Discard changes"
          }
          confirmTone="danger"
          busy={busy}
          revisionKey={removing ? item.revision : (account?.revision ?? item.revision)}
          onConfirm={() => {
            if (typeof confirm === "object") onSelect(confirm.select);
            else if (confirm === "remove" || confirm === "revoke") void perform(confirm);
            else if (confirm === "reload") onReload(name, "", connectionId);
            else onBack();
          }}
        />
      ) : null}
    </>
  );
}
