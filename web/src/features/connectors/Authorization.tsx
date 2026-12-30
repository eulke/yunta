import { ExternalLink, ShieldCheck } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui";
import { presentError } from "../../lib/presentError";
import { yuntaClient } from "../../protocol/client";
import type {
  ConnectorListResult,
  ConnectorSettings,
  ConnectorView,
} from "../../protocol/generated";
import { FORM_FIELD_CLASS, FORM_HINT_CLASS, FORM_LABEL_CLASS } from "../workspace/workspaceForms";
import { CopyLine, SetupLink } from "./Delivery";

/** Poll every two seconds so approval appears promptly without a tight request loop. */
const CONSENT_POLL_MS = 2_000;

async function takeCredentials(form: HTMLFormElement) {
  const fields = Array.from(
    form.querySelectorAll<HTMLInputElement>("input[name]"),
    async (input) => {
      const value = input.type === "file" ? await input.files?.[0]?.text() : input.value;
      return [input.name, value ?? ""] as const;
    },
  );
  form.reset();
  return Object.fromEntries((await Promise.all(fields)).filter(([, value]) => value.length));
}

// An authorization error can echo a submitted field or a pending ID, including in its diagnostic fields.
function authorizationError(error: unknown, remote: boolean) {
  const { code, rule } = presentError(error).technical;
  if (rule === "connector_vault" || rule === "connector_vault_config")
    return {
      code,
      problem: "Yunta can’t access the credential store.",
      fix: remote
        ? "Ask your server administrator to check the store’s configuration and permissions, then try again."
        : "Unlock the store on this computer and allow Yunta to use it, then try again.",
    };
  if (rule === "connector_identity")
    return { code, problem: "The account doesn’t match. Check the app and account you selected." };
  if (code === "refused" || code === "invalid")
    return {
      code,
      problem: "Couldn’t connect. Check the app credentials and permissions, then try again.",
    };
  if (code === "unavailable" || code === "internal")
    return {
      code,
      problem: "Couldn’t confirm the connection. Reload settings before trying again.",
    };
  return { code };
}

function validConsent(endpoint: string | undefined, url: string, pendingId: string) {
  const link = URL.parse(url);
  return (
    link?.protocol === "https:" &&
    !link.username &&
    !link.password &&
    link.origin + link.pathname === endpoint &&
    url.startsWith(`${endpoint}?`) &&
    !url.includes("#") &&
    !!link.searchParams.get("state") &&
    !url.includes(pendingId) &&
    !Array.from(link.searchParams).some(
      ([key, value]) => key.includes(pendingId) || value.includes(pendingId),
    )
  );
}

function cancelConsent(pendingId: string) {
  void yuntaClient
    .call("connector.complete", { pending_id: pendingId, cancel: true })
    .catch(() => undefined);
}

export function Authorization({
  item,
  host,
  account,
  disabled,
  connecting,
  onBusy,
  onDirtyChange,
  onConnected,
  onCancel,
  onError,
}: {
  item: ConnectorView;
  host: ConnectorListResult;
  account: ConnectorSettings | undefined;
  disabled: boolean;
  connecting: boolean;
  onBusy: (busy: boolean) => void;
  onDirtyChange: (dirty: boolean) => void;
  onConnected: (id: string) => void;
  onCancel: () => void;
  onError: (error: unknown) => void;
}) {
  const { description } = item;
  const { name, title, action } = description;
  const choices =
    !account && description.fields.some((field) => field.reusable)
      ? item.connections.filter((c) => c.permissions.manage && c.state !== "revoking")
      : [];
  const [registration, setRegistration] = useState(choices[0]?.id ?? "");
  const fields = registration
    ? description.fields.filter((field) => !field.reusable)
    : description.fields;
  const request = useRef<AbortController | null>(null);
  const pendingId = useRef<string | undefined>(undefined);
  const timer = useRef<number | undefined>(undefined);
  const [consent, setConsent] = useState<
    "ready" | "cancelled" | { url: string; cancelling: boolean }
  >("ready");
  const link = useRef<HTMLAnchorElement>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => {
    if (typeof consent === "object" && !consent.cancelling) link.current?.focus();
    else heading.current?.focus();
  }, [consent]);
  useEffect(
    () => () => {
      window.clearTimeout(timer.current);
      request.current?.abort();
      if (pendingId.current) cancelConsent(pendingId.current);
    },
    [],
  );

  async function perform(step: HTMLFormElement | "poll" | "cancel") {
    const cancel = step === "cancel";
    if (request.current && !cancel) return;
    if (cancel) {
      window.clearTimeout(timer.current);
      request.current?.abort();
      setConsent((previous) =>
        typeof previous === "object" ? { ...previous, cancelling: true } : previous,
      );
    }
    const controller = new AbortController();
    const { signal } = controller;
    request.current = controller;
    try {
      if (typeof step !== "string") {
        onBusy(true);
        setConsent("ready");
        onDirtyChange(false);
        onError(undefined);
      }
      const result =
        typeof step === "string"
          ? await yuntaClient.call(
              "connector.complete",
              { pending_id: pendingId.current ?? "", cancel },
              { signal },
            )
          : await authorize(step, signal);
      if (signal.aborted) {
        if (result.kind === "consent") cancelConsent(result.pending_id);
        return;
      }
      if (result.kind === "consent") {
        if (!validConsent(description.consent?.url, result.url, result.pending_id)) {
          cancelConsent(result.pending_id);
          throw new Error("Invalid consent link.");
        }
        pendingId.current = result.pending_id;
        setConsent({ url: result.url, cancelling: false });
      }
      if (result.kind === "waiting" || result.kind === "consent") {
        if (!pendingId.current) throw new Error("No pending authorization.");
        timer.current = window.setTimeout(() => void perform("poll"), CONSENT_POLL_MS);
        return;
      }
      pendingId.current = undefined;
      if (result.kind === "connected") onConnected(result.connection);
      else setConsent("cancelled");
    } catch (error) {
      if (signal.aborted) return;
      pendingId.current = undefined;
      setConsent("ready");
      onError(authorizationError(error, host.remote));
    } finally {
      if (!signal.aborted) {
        request.current = null;
        if (!pendingId.current) {
          onBusy(false);
        }
      }
    }
  }

  async function authorize(form: HTMLFormElement, signal: AbortSignal) {
    const credentials = await takeCredentials(form);
    signal.throwIfAborted();
    return yuntaClient.call(
      "connector.authorize",
      {
        name,
        revision: account?.revision ?? item.revision,
        ...(host.organization ? { organization: host.organization } : {}),
        ...(account ? { connection: account.id } : {}),
        ...(registration ? { registration } : {}),
        credentials,
      },
      { signal },
    );
  }

  if (typeof consent === "object")
    return (
      <section className="space-y-3">
        <h2 className="text-title3 text-ink-primary">Finish connecting {title}</h2>
        <p role="status" className="text-body text-ink-muted">
          Approve access in {title}, then return here. Yunta is waiting for approval.
        </p>
        <div className="flex flex-wrap items-center gap-3">
          <a
            ref={link}
            href={consent.url}
            target="_blank"
            rel="noopener noreferrer"
            className="inline-flex min-h-11 items-center gap-2 text-label text-tone-accent-fg underline underline-offset-4 focus-visible:outline-border-focus"
          >
            Open {title} <ExternalLink className="size-4" aria-hidden />
          </a>
          <Button size="sm" disabled={consent.cancelling} onClick={() => void perform("cancel")}>
            {consent.cancelling ? "Cancelling…" : "Cancel"}
          </Button>
        </div>
      </section>
    );

  return (
    <form
      method="post"
      autoComplete="off"
      onSubmit={(event) => {
        event.preventDefault();
        if (!disabled) void perform(event.currentTarget);
      }}
    >
      <fieldset disabled={disabled} className="min-w-0 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h2
            ref={heading}
            tabIndex={-1}
            className="text-title3 text-ink-primary focus:outline-none"
          >
            {account ? `Replace credentials for ${account.account}` : `Connect ${title}`}
          </h2>
          <SetupLink description={description} />
        </div>
        <p className="flex max-w-prose items-start gap-2 text-body text-ink-muted">
          <ShieldCheck className="mt-0.5 size-4 shrink-0" aria-hidden />
          {description.permission}
        </p>
        {consent === "cancelled" ? (
          <p role="status" className="text-body text-ink-muted">
            {title} authorization cancelled.
          </p>
        ) : null}
        {description.consent && host.consent_redirect ? (
          <div className="space-y-1.5">
            <p className="text-label text-ink-body">
              Add this redirect URL to the OAuth settings for your {title} app.
            </p>
            <CopyLine value={host.consent_redirect} label={`${title} redirect URL`} />
          </div>
        ) : null}
        {choices.length ? (
          <label className={FORM_LABEL_CLASS}>
            <span className="block">App registration</span>
            <select
              className={`${FORM_FIELD_CLASS} min-h-10 pointer-coarse:min-h-11 pointer-coarse:text-base`}
              value={registration}
              onChange={(event) => {
                setRegistration(event.target.value);
                onDirtyChange(false);
              }}
            >
              {choices.map((choice) => (
                <option key={choice.id} value={choice.id}>
                  Use the app for {choice.account}
                </option>
              ))}
              <option value="">Register another app</option>
            </select>
          </label>
        ) : null}
        {account ? (
          <p className="text-label font-normal text-ink-muted">
            Enter only the fields you want to replace. Blank fields keep their saved values.
          </p>
        ) : null}
        {fields.length ? (
          <div
            key={registration}
            className="grid gap-4 sm:grid-cols-2"
            onChange={(event) => {
              onDirtyChange(
                Array.from(event.currentTarget.querySelectorAll("input")).some(
                  (input) => !!input.value || !!input.files?.length,
                ),
              );
            }}
          >
            {fields.map(({ key, label, kind, hint }) => (
              <div className="min-w-0 space-y-1.5" key={key}>
                <label className={FORM_LABEL_CLASS} htmlFor={`connector-${key}`}>
                  {label}
                </label>
                <input
                  id={`connector-${key}`}
                  name={key}
                  type={
                    kind === "private_key"
                      ? "file"
                      : kind === "identifier"
                        ? "text"
                        : kind === "secret"
                          ? "password"
                          : "url"
                  }
                  accept={kind === "private_key" ? ".pem" : undefined}
                  required={!account}
                  autoComplete={kind === "secret" ? "new-password" : "off"}
                  spellCheck={false}
                  autoCapitalize="none"
                  aria-describedby={`hint-${key}`}
                  className={`${FORM_FIELD_CLASS} min-h-10 file:mr-2 file:cursor-pointer file:font-medium file:text-tone-accent-fg pointer-coarse:min-h-11 pointer-coarse:text-base`}
                />
                <p id={`hint-${key}`} className={FORM_HINT_CLASS}>
                  {hint}
                </p>
              </div>
            ))}
          </div>
        ) : null}
        <p className="text-label font-normal text-ink-muted">
          Yunta protects credentials with {host.store}.
          {host.requires_approval
            ? " An approver must review this connection before it can run."
            : ""}
        </p>
        <div className="flex flex-wrap items-center gap-2">
          <Button type="submit" variant="primary" aria-busy={connecting}>
            {connecting ? "Connecting…" : action}
          </Button>
          {item.connections.length ? (
            <Button variant="ghost" onClick={onCancel}>
              Cancel
            </Button>
          ) : null}
        </div>
      </fieldset>
    </form>
  );
}
