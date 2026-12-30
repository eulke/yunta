import { Check, ChevronRight, Copy, ExternalLink } from "lucide-react";
import { useRef, useState } from "react";
import { Button } from "../../components/ui";
import { copyText } from "../../lib/ui-helpers";
import type { ConnectorDescription, ConnectorSettings } from "../../protocol/generated";

export function CopyLine({ value, label }: { value: string; label: string }) {
  const code = useRef<HTMLElement>(null);
  const [copied, setCopied] = useState<boolean>();
  async function copy() {
    const ok = await copyText(value);
    setCopied(ok);
    if (!ok && code.current) window.getSelection()?.selectAllChildren(code.current);
  }
  return (
    <div>
      <div className="flex items-center justify-between gap-2 rounded-sm border border-border-subtle bg-surface-canvas py-1.5 pl-3 pr-1.5">
        <code
          ref={code}
          className="min-w-0 select-all font-mono text-code text-ink-primary [overflow-wrap:anywhere]"
        >
          {value}
        </code>
        <Button
          size="sm"
          className="shrink-0 pointer-coarse:min-h-11"
          aria-label={`Copy ${label}`}
          onClick={copy}
        >
          {copied ? (
            <Check className="size-4" aria-hidden />
          ) : (
            <Copy className="size-4" aria-hidden />
          )}
          {copied ? "Copied" : "Copy"}
        </Button>
      </div>
      <span role="status" className={copied === false ? "text-label text-ink-muted" : "sr-only"}>
        {copied === false
          ? "Use your device’s Copy command on the selected text."
          : copied
            ? "Copied"
            : ""}
      </span>
    </div>
  );
}

export function SetupLink({ description }: { description: ConnectorDescription }) {
  return description.help.startsWith("https://") ? (
    <a
      className="inline-flex items-center gap-1.5 text-label text-tone-accent-fg underline-offset-4 hover:underline focus-visible:outline-border-focus"
      href={description.help}
      target="_blank"
      rel="noopener noreferrer"
    >
      {description.title} setup guide <ExternalLink aria-hidden className="size-3.5" />
    </a>
  ) : null;
}

export function OperatorGuide({
  description,
  registered,
}: {
  description: ConnectorDescription;
  registered: boolean;
}) {
  const command = `yunta bridge ${description.name}`;
  return (
    <section className="space-y-4 text-body text-ink-body">
      <h2 className="text-title2 text-ink-primary">
        {registered ? "Manage on the host" : "Install on the host"}
      </h2>
      {registered ? (
        <p>
          Yunta recognizes this connector. Check its status or change its settings on the computer
          that runs it.
        </p>
      ) : (
        <>
          <p>Ask the operator to run this command on the computer that runs the connector.</p>
          <CopyLine value={`yunta bridge install ${description.name}`} label="install command" />
        </>
      )}
      <p>
        See “Install a bridge” in the Yunta manual for access and setup. Check the available options
        on the host.
      </p>
      <CopyLine value={`${command} --help`} label="help command" />
      <SetupLink description={description} />
      {registered ? (
        <details className="space-y-3 border-t border-border-subtle pt-4">
          <summary className="cursor-pointer text-label text-tone-danger-fg">
            Uninstall on the host
          </summary>
          <p>
            Stop the connector first. Removing the program leaves linked accounts and run history in
            Yunta.
          </p>
          <CopyLine value={`yunta bridge remove ${description.name}`} label="uninstall command" />
        </details>
      ) : null}
    </section>
  );
}

export function Delivery({
  description,
  settings,
  remote,
}: {
  description: ConnectorDescription;
  settings: ConnectorSettings;
  remote: boolean;
}) {
  const [first] = settings.listeners;
  if (!first) return null;
  const shared = settings.authentication === "installation";
  const publicHost =
    remote &&
    window.location.protocol === "https:" &&
    settings.listeners.every(({ callback }) => callback?.startsWith("/hooks/"));
  const names = new Map(settings.policy.sources.map(({ id, title }) => [id, title]));
  function endpoints(base: string, source?: string) {
    return description.endpoints.map(({ label, path }) => (
      <div key={path} className="space-y-1.5">
        <p className="text-label text-ink-body">{label}</p>
        <CopyLine
          key={base + path}
          value={base + path}
          label={`${label} address${source ? ` for ${source}` : ""}`}
        />
      </div>
    ));
  }
  return (
    <section className="space-y-3 border-t border-border-subtle pt-5">
      <h2
        id="connector-webhooks"
        tabIndex={-1}
        className="scroll-mt-20 text-title3 text-ink-primary focus:outline-none"
      >
        Webhooks
      </h2>
      <p className="max-w-prose text-body text-ink-muted">
        {shared
          ? publicHost
            ? `Set this webhook once in your ${description.title} app. It covers all linked ${description.sources}.`
            : `Use one webhook for your ${description.title} app. Add this path to the public HTTPS address of your Yunta host.`
          : publicHost
            ? `Copy each address into ${description.title}. Make sure ${description.title} can reach this server.`
            : `Use a public HTTPS address in ${description.title} and forward it to the local address shown for each endpoint.`}{" "}
        Yunta verifies the webhook when it receives a signed request.
      </p>
      <SetupLink description={description} />
      {shared && first.callback?.startsWith("/hooks/")
        ? endpoints(`${publicHost ? window.location.origin : ""}${first.callback}`)
        : null}
      <ul className="divide-y divide-border-subtle">
        {settings.listeners.map((listener) => {
          const source = listener.source ? (names.get(listener.source) ?? listener.source) : null;
          return (
            <li key={listener.port} className="space-y-3 py-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                {source ? (
                  <p className="text-body font-semibold text-ink-primary">{source}</p>
                ) : null}
                <p className="text-label text-ink-muted">
                  {listener.running ? "Running" : "Stopped"} ·{" "}
                  <span
                    className={listener.received ? "text-tone-success-fg" : "text-tone-warning-fg"}
                  >
                    {listener.received ? "Webhook verified" : "Webhook pending"}
                  </span>
                </p>
              </div>
              {!shared
                ? endpoints(
                    publicHost
                      ? `${window.location.origin}${listener.callback}`
                      : `http://127.0.0.1:${listener.port}`,
                    source ?? undefined,
                  )
                : null}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

export const disclosureClass =
  "flex min-h-10 w-fit cursor-pointer list-none items-center gap-1.5 text-label text-ink-muted hover:text-ink-primary pointer-coarse:min-h-11 [&::-webkit-details-marker]:hidden";

export function OtherHost({ description }: { description: ConnectorDescription }) {
  return (
    <details className="group space-y-2">
      <summary className={disclosureClass}>
        <ChevronRight className="size-4 group-open:rotate-90" aria-hidden />
        Run on another computer
      </summary>
      <p className="text-body text-ink-muted">
        Start Yunta on a computer that stays online. Open Settings in that installation to connect{" "}
        {description.title} there.
      </p>
    </details>
  );
}
