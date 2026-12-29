import { ArrowLeft, CircleCheck, Link2, RefreshCw, ShieldCheck, Trash2 } from "lucide-react";
import { type ReactNode, useEffect, useEffectEvent, useRef, useState } from "react";
import { ConfirmModal } from "../../components/ConfirmModal";
import { ErrorBanner } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { presentError } from "../../lib/presentError";
import { isTypingOrDialogOpen } from "../../lib/ui-helpers";
import { yuntaClient } from "../../protocol/client";
import type {
  ConnectorCatalog,
  ConnectorDescription,
  ConnectorDiscovery,
  ConnectorSettings,
  ConnectorState,
} from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";
import { Delivery, OtherHost, SetupLink } from "./Delivery";
import { Routing } from "./Routing";
import { sameRoutes, unavailableDestinations } from "./routes";

type Action = "check" | "save" | "remove" | "update";
type Confirmation = "back" | "reload" | "remove";

/** Only the input elements retain the changed fields between a check and a save. */
function changes(form: HTMLFormElement | null) {
  if (!form) return {};
  const fields = new FormData(form);
  return Object.fromEntries(
    [...fields].filter(
      (entry): entry is [string, string] => typeof entry[1] === "string" && entry[1].length > 0,
    ),
  );
}

export function ConnectorDetails({
  description,
  state,
  settings,
  catalog,
  remote,
  onBack,
  onReload,
  onAccounts,
  onDirtyChange,
  children,
}: {
  description: ConnectorDescription;
  state: ConnectorState;
  settings: ConnectorSettings;
  catalog: ConnectorCatalog;
  remote: boolean;
  onBack: () => void;
  onReload: (name?: string, message?: string) => void;
  onAccounts: () => void;
  onDirtyChange: (dirty: boolean) => void;
  children: ReactNode;
}) {
  const { title, name, fields } = description;
  const { revision, policy } = settings;
  const form = useRef<HTMLFormElement>(null);
  const alert = useRef<HTMLDivElement>(null);
  const request = useRef<AbortController | null>(null);
  const [editing, setEditing] = useState(!settings.account);
  const [changed, setChanged] = useState(false);
  const [checked, setChecked] = useState<ConnectorDiscovery>();
  const [routes, setRoutes] = useState(policy.routes);
  const [pending, setPending] = useState<Action>();
  const [confirm, setConfirm] = useState<Confirmation>();
  const [failure, setFailure] = useState<ReturnType<typeof presentError>>();
  const dirty = changed || !sameRoutes(policy.routes, routes);
  const stale = failure?.technical.code === "conflict";
  const account = checked?.account_label ?? checked?.account ?? settings.account;
  const sources = checked?.sources ?? policy.sources;
  const sourceIds = new Set(sources.map((source) => source.id));
  const missingSource = Object.keys(routes).some((id) => !sourceIds.has(id));
  const unavailable = unavailableDestinations(routes, catalog);
  const ready = !!settings.account && (!changed || !!checked);
  const busy = !!pending;

  const clearDirty = useEffectEvent(() => onDirtyChange(false));
  useEffect(() => {
    onDirtyChange(dirty);
  }, [onDirtyChange, dirty]);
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
      else onBack();
    }
    document.addEventListener("keydown", handleEscape);
    return () => document.removeEventListener("keydown", handleEscape);
  }, [busy, confirm, dirty, onBack]);

  async function perform(action: Action) {
    if (request.current || stale) return;
    const controller = new AbortController();
    request.current = controller;
    const { signal } = controller;
    const params = { name, revision };
    const credentials =
      (action === "check" && changed) || (action === "save" && (!settings.account || changed))
        ? changes(form.current)
        : {};
    setPending(action);
    setFailure(undefined);
    try {
      if (action === "check") {
        setChecked(undefined);
        const result = await yuntaClient.call(
          "connector.check",
          { ...params, credentials },
          { signal },
        );
        if (signal.aborted) return;
        setChecked(result);
        setEditing(false);
        return;
      }
      const result =
        action === "save"
          ? await yuntaClient.call(
              "connector.save",
              { ...params, credentials, routes: settings.account ? routes : {} },
              { signal },
            )
          : action === "update"
            ? await yuntaClient.call("connector.install", params, { signal })
            : await yuntaClient.call("connector.remove", params, { signal });
      if (signal.aborted) return;
      if (!result.ok) throw new Error(result.detail || "Yunta could not apply this change.");
      form.current?.reset();
      if (action === "remove") onReload(undefined, `${title} uninstalled.`);
      else if (action === "update") onReload(name, `${title} updated.`);
      else if (settings.account) onReload(undefined, `${title} settings saved.`);
      else onReload(name, `${title} account verified.`);
    } catch (error) {
      if (signal.aborted) return;
      const issue = presentError(error);
      const text = [issue.problem, issue.fix, issue.technical.rule, issue.technical.faultId];
      setFailure(
        Object.values(credentials).some((value) => text.some((field) => field?.includes(value)))
          ? presentError({ code: issue.technical.code })
          : issue,
      );
      if (action === "check") setEditing(true);
      setConfirm(undefined);
    } finally {
      if (!signal.aborted) {
        request.current = null;
        setPending(undefined);
      }
    }
  }

  const reload = () => (dirty ? setConfirm("reload") : onReload(name));
  const goBack = () => (dirty ? setConfirm("back") : onBack());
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
          title="Reload settings and delivery status"
        >
          <RefreshCw className="size-3.5" aria-hidden />
          Reload
        </Button>
      </div>
      {children}
      {failure ? (
        <div ref={alert} tabIndex={-1} className="focus:outline-none">
          <ErrorBanner
            error={{ ...failure, ...failure.technical }}
            action={
              <Button size="sm" onClick={reload}>
                Reload settings
              </Button>
            }
          />
        </div>
      ) : null}
      {state === "needs_update" ? (
        <div className="space-y-3">
          <p>
            Update {title} to use it with this installation of Yunta. Your settings stay in place.
          </p>
          <Button variant="primary" disabled={busy || stale} onClick={() => void perform("update")}>
            {pending === "update" ? "Updating…" : `Update ${title}`}
          </Button>
        </div>
      ) : (
        <>
          <form
            ref={form}
            autoComplete="off"
            onSubmit={(event) => {
              event.preventDefault();
              void perform(settings.account ? "check" : "save");
            }}
            onChange={() => {
              setChecked(undefined);
              setChanged(Object.keys(changes(form.current)).length > 0);
              setFailure(undefined);
            }}
          >
            <fieldset disabled={busy || stale} className="min-w-0 space-y-4">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <h2 className="text-title3 text-ink-primary">
                    {account ? "Account" : "Account access"}
                  </h2>
                  {account ? (
                    <p className="mt-1 text-body text-ink-body [overflow-wrap:anywhere]">
                      {account}
                    </p>
                  ) : null}
                </div>
                {!editing ? (
                  <Button size="sm" variant="ghost" onClick={() => setEditing(true)}>
                    Change credentials
                  </Button>
                ) : (
                  <SetupLink description={description} />
                )}
              </div>
              {editing || changed ? (
                <div hidden={!editing} className="space-y-4">
                  <p className="flex max-w-prose items-start gap-2 text-body text-ink-muted">
                    <ShieldCheck className="mt-0.5 size-4 shrink-0" aria-hidden />
                    {description.permission}
                  </p>
                  {settings.account ? (
                    <p className="text-label font-normal text-ink-muted">
                      Leave fields blank to keep saved values.{" "}
                      {fields.some((field) => field.kind === "url")
                        ? "For a different site, enter all fields."
                        : null}
                    </p>
                  ) : null}
                  <div className="grid gap-4 sm:grid-cols-2">
                    {fields.map((field) => (
                      <div className="min-w-0 space-y-1.5" key={field.key}>
                        <label className={FORM_LABEL_CLASS} htmlFor={`connector-${field.key}`}>
                          {field.label}
                        </label>
                        <input
                          id={`connector-${field.key}`}
                          name={field.key}
                          type={field.kind === "secret" ? "password" : field.kind}
                          required={!settings.account}
                          placeholder={settings.account ? "Saved" : undefined}
                          autoComplete={field.kind === "secret" ? "new-password" : "off"}
                          spellCheck={false}
                          autoCapitalize="none"
                          aria-describedby={`hint-${field.key}`}
                          className={`${FORM_FIELD_CLASS} min-h-10 pointer-coarse:min-h-11 pointer-coarse:text-base`}
                        />
                        <p id={`hint-${field.key}`} className={FORM_HINT_CLASS}>
                          {field.hint}
                        </p>
                      </div>
                    ))}
                  </div>
                </div>
              ) : null}
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="submit"
                  variant={editing ? "primary" : "secondary"}
                  size="sm"
                  aria-busy={pending === "check" || (!settings.account && pending === "save")}
                  disabled={!!settings.account && editing && !changed}
                >
                  {!settings.account
                    ? pending === "save"
                      ? "Connecting…"
                      : `Connect ${title}`
                    : pending === "check"
                      ? "Checking…"
                      : editing
                        ? "Continue"
                        : `Refresh ${description.sources}`}
                </Button>
                {editing && settings.account ? (
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => {
                      form.current?.reset();
                      setChanged(false);
                      setChecked(undefined);
                      setEditing(false);
                      setFailure(undefined);
                    }}
                  >
                    Cancel
                  </Button>
                ) : null}
                {checked ? (
                  <span
                    role="status"
                    className="inline-flex items-center gap-1.5 text-label text-tone-success-fg"
                  >
                    <CircleCheck className="size-4" aria-hidden />
                    Account verified. {changed ? "Save changes to use it." : "Sources refreshed."}
                  </span>
                ) : null}
              </div>
            </fieldset>
          </form>
          {ready ? (
            <fieldset
              disabled={busy || stale}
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
                  Some destinations are unavailable. Edit the affected links or remove them before
                  saving.
                </p>
              ) : null}
              <Routing
                description={description}
                catalog={catalog}
                sources={sources}
                routes={routes}
                saved={policy}
                unavailable={unavailable}
                onChange={setRoutes}
              />
              {dirty || state === "stopped" ? (
                <Button
                  variant="primary"
                  disabled={missingSource || !!unavailable.size}
                  aria-busy={pending === "save"}
                  onClick={() => void perform("save")}
                >
                  {pending === "save"
                    ? "Saving…"
                    : state === "stopped" && !dirty
                      ? "Save and restart"
                      : "Save changes"}
                </Button>
              ) : null}
            </fieldset>
          ) : null}
          <Delivery description={description} settings={settings} remote={remote} />
          {settings.account ? (
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
              <p className="text-label font-normal text-ink-muted">
                Link each person’s account to use their Yunta permissions.
              </p>
              <Button
                variant="ghost"
                size="sm"
                disabled={busy}
                className="text-tone-accent-fg!"
                onClick={onAccounts}
              >
                <Link2 className="size-4" aria-hidden />
                Linked accounts
              </Button>
            </div>
          ) : null}
          {!remote && settings.account ? <OtherHost description={description} /> : null}
        </>
      )}
      <footer className="border-t border-border-subtle pt-3">
        <Button
          size="sm"
          variant="ghost"
          className="-ml-2.5 text-tone-danger-fg!"
          disabled={busy || stale}
          onClick={() => setConfirm("remove")}
        >
          <Trash2 className="size-4" aria-hidden />
          Uninstall {title}
        </Button>
      </footer>
      {confirm ? (
        <ConfirmModal
          open
          onOpenChange={() => setConfirm(undefined)}
          title={confirm === "remove" ? `Uninstall ${title}?` : "Discard unsaved changes?"}
          description={
            confirm === "remove"
              ? `This removes the connector from ${remote ? "this server" : "this computer"}. New requests and updates through ${title} stop${remote ? " for everyone on this server" : ""}.`
              : confirm === "reload"
                ? "Reloading replaces your changes with the saved settings."
                : "Your saved settings stay the same."
          }
          confirmLabel={
            confirm === "remove"
              ? `Uninstall ${title}`
              : confirm === "reload"
                ? "Discard and reload"
                : "Discard changes"
          }
          confirmTone="danger"
          busy={busy}
          revisionKey={revision}
          onConfirm={() => {
            if (confirm === "remove") void perform("remove");
            else if (confirm === "reload") onReload(name);
            else onBack();
          }}
        >
          {confirm === "remove" ? (
            <p>
              Run history and linked accounts stay in Yunta. Access in {title} is unchanged.{" "}
              {dirty ? "Unsaved changes are discarded." : null}
            </p>
          ) : null}
        </ConfirmModal>
      ) : null}
    </>
  );
}
