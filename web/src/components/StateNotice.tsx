import { Link } from "@tanstack/react-router";
import { AlertTriangle, CheckCircle2, Lock, RefreshCw, ShieldOff } from "lucide-react";
import type { ReactNode } from "react";
import { YuntaRpcError } from "../protocol/client";
import { Button } from "./ui";

export function LoadingSkeleton({
  rows = 3,
  label = "Loading",
}: {
  rows?: number;
  label?: string;
}) {
  const keys = Array.from({ length: rows }, (_, n) => `row-${n + 1}`);
  return (
    <div role="status" aria-busy="true" aria-label={label} className="space-y-3">
      {keys.map((rowKey) => (
        <div
          key={rowKey}
          className="h-16 rounded-md border border-border-subtle bg-surface-subtle animate-pulse"
        />
      ))}
    </div>
  );
}

export function EmptyState({
  title,
  description,
  icon = "check",
  action,
}: {
  title: string;
  description: string;
  icon?: "check" | "shield";
  action?: ReactNode;
}) {
  return (
    <div
      role="status"
      className="flex flex-col items-start gap-2 border-b border-border-subtle py-6"
    >
      <div className="text-tone-success-fg">
        {icon === "shield" ? (
          <ShieldOff className="h-5 w-5" />
        ) : (
          <CheckCircle2 className="h-5 w-5" />
        )}
      </div>
      <h2 className="text-title3 text-ink-primary">{title}</h2>
      <p className="max-w-prose text-body text-ink-muted">{description}</p>
      {action ? <div className="mt-2">{action}</div> : null}
    </div>
  );
}

export function ErrorBanner({
  error,
  onRetry,
  action,
}: {
  error: unknown;
  onRetry?: () => void;
  action?: ReactNode;
}) {
  const message =
    error instanceof YuntaRpcError
      ? error.fix
      : error instanceof Error
        ? error.message
        : "An unexpected error occurred.";
  const rule = error instanceof YuntaRpcError ? error.rule : undefined;
  return (
    <div
      role="alert"
      className="flex flex-wrap items-start justify-between gap-3 rounded-md border border-tone-danger-border bg-tone-danger-bg px-4 py-3 text-body text-tone-danger-fg"
    >
      <div className="flex items-start gap-2.5 min-w-0">
        <AlertTriangle className="h-4 w-4 shrink-0 mt-1" />
        <div className="min-w-0">
          <p className="font-medium break-words">{message}</p>
          {rule ? <p className="text-caption opacity-85 font-mono mt-0.5">{rule}</p> : null}
        </div>
      </div>
      {action || onRetry ? (
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          {action}
          {onRetry ? (
            <Button variant="secondary" size="sm" onClick={onRetry}>
              <RefreshCw className="h-3.5 w-3.5" />
              Retry
            </Button>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

export function MaintenanceNotice({ reason }: { reason: string }) {
  return (
    <section
      aria-label="Maintenance Mode notice"
      className="flex flex-wrap items-start justify-between gap-3 rounded-md border border-tone-warning-border bg-tone-warning-bg/60 p-4 text-body text-tone-warning-fg"
    >
      <div className="flex items-start gap-2.5 min-w-0">
        <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
        <div className="min-w-0 space-y-1">
          <p className="font-medium">Workspace paused during Maintenance Mode</p>
          <p className="text-caption opacity-90 break-words">{reason}</p>
        </div>
      </div>
      <Link
        to="/daemon"
        className="inline-flex shrink-0 items-center rounded-sm border border-tone-warning-border bg-surface-base px-3 py-1.5 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
      >
        Open Migrations
      </Link>
    </section>
  );
}

export function ReadOnlyBanner({ role }: { role: string }) {
  return (
    <div
      role="status"
      className="flex items-center gap-2 rounded-md border border-tone-info-border bg-tone-info-bg px-3.5 py-2 text-label text-tone-info-fg"
    >
      <Lock className="h-4 w-4 shrink-0" />
      <span>Read-only session ({role}). Mutating actions are disabled for this role.</span>
    </div>
  );
}

export function PolicyDisabledNotice({ title, reason }: { title: string; reason: string }) {
  return (
    <div role="status" className="flex items-start gap-3 border-b border-border-subtle py-6">
      <ShieldOff className="h-5 w-5 shrink-0 text-ink-muted mt-0.5" />
      <div>
        <h2 className="text-title3 text-ink-primary">{title}</h2>
        <p className="mt-1 max-w-prose text-body text-ink-muted">{reason}</p>
      </div>
    </div>
  );
}
