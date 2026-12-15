import { KeyRound, RefreshCw, Terminal } from "lucide-react";
import yuntaLogo from "../brand/yunta.svg?no-inline";
import type { YuntaRpcError } from "../protocol/client";
import { Button } from "./ui";

export function SessionRequiredScreen({
  error,
  onRetry,
}: {
  error: YuntaRpcError;
  onRetry: () => void;
}) {
  const isLocalHost =
    window.location.hostname === "127.0.0.1" ||
    window.location.hostname === "localhost" ||
    window.location.hostname === "[::1]";

  return (
    <main className="min-h-dvh bg-surface-canvas px-4 py-12 flex items-center justify-center">
      <section className="w-full max-w-[32rem] rounded-lg border border-border-default bg-surface-base p-6 shadow-sm">
        <img src={yuntaLogo} alt="Yunta" width="107" height="28" className="mb-5" />
        <div className="flex items-center gap-2.5 text-tone-warning-fg">
          <KeyRound className="h-5 w-5 shrink-0" />
          <span className="text-label font-medium">Session required</span>
        </div>

        <h1 className="mt-2 text-title1 text-ink-primary">Sign in to continue</h1>
        <p className="mt-2 text-body text-ink-body">
          {error.fix || "Your browser session is missing or has expired."}
        </p>

        <div className="mt-5 space-y-3">
          {isLocalHost ? (
            <div className="rounded-md border border-border-subtle bg-surface-subtle p-3.5">
              <div className="flex items-center gap-2 text-label text-ink-primary">
                <Terminal className="h-4 w-4 text-ink-muted" />
                <span>Local daemon</span>
              </div>
              <p className="mt-1 text-body text-ink-muted">
                Run{" "}
                <code className="rounded-xs bg-surface-base px-1.5 py-0.5 font-mono text-code text-ink-primary">
                  yunta open
                </code>{" "}
                in your terminal to start a fresh authenticated browser session.
              </p>
            </div>
          ) : null}

          <div className="rounded-md border border-border-subtle bg-surface-subtle p-3.5">
            <div className="flex items-center gap-2 text-label text-ink-primary">
              <KeyRound className="h-4 w-4 text-ink-muted" />
              <span>Remote server</span>
            </div>
            <p className="mt-1 text-body text-ink-muted">
              Open a fresh GateLink from your GitHub, Slack, or Jira notification, or run{" "}
              <code className="rounded-xs bg-surface-base px-1.5 py-0.5 font-mono text-code text-ink-primary">
                yunta open --server &lt;name&gt;
              </code>
              .
            </p>
          </div>
        </div>

        <div className="mt-5 flex items-center justify-between gap-3">
          {error.rule ? (
            <span className="font-mono text-caption text-ink-muted">{error.rule}</span>
          ) : (
            <span />
          )}
          <Button variant="primary" onClick={onRetry}>
            <RefreshCw className="h-4 w-4" />
            Retry session
          </Button>
        </div>
      </section>
    </main>
  );
}
