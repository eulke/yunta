import { Link } from "@tanstack/react-router";
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  Lock,
  RefreshCw,
  ShieldOff,
  X,
} from "lucide-react";
import {
  Component,
  type ErrorInfo,
  type ReactNode,
  useEffect,
  useId,
  useRef,
  useState,
} from "react";
import {
  copyText as copyPresentedText,
  formatTechnicalDetails,
  presentError,
} from "../lib/presentError";
import { copyText as writeClipboard } from "../lib/ui-helpers";
import { Button } from "./ui";

const CHUNK_RELOAD_STORAGE_KEY = "yunta.web.chunkReloadAttempt";
/** Cooldown in ms before another automatic reload may be attempted for the same URL. */
const CHUNK_RELOAD_COOLDOWN_MS = 30_000;
/** Duration in ms to show the "Copied" confirmation on the copy-details button. */
const COPY_FEEDBACK_MS = 1_500;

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
  onDismiss,
  action,
  announce = true,
}: {
  error: unknown;
  onRetry?: () => void;
  onDismiss?: () => void;
  action?: ReactNode;
  announce?: boolean;
}) {
  const presented = presentError(error);
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [copied, setCopied] = useState(false);
  const copyTimerRef = useRef<number | null>(null);
  const detailsId = useId();

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  const handleCopy = () => {
    void writeClipboard(copyPresentedText(presented)).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
      copyTimerRef.current = window.setTimeout(() => {
        copyTimerRef.current = null;
        setCopied(false);
      }, COPY_FEEDBACK_MS);
    });
  };

  return (
    <div className="flex flex-col gap-2.5 rounded-md border border-tone-danger-border bg-tone-danger-bg px-4 py-3 text-body text-tone-danger-fg">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div
          role={announce ? "alert" : "status"}
          className="flex items-start gap-2.5 min-w-0 flex-1"
        >
          <AlertTriangle className="h-4 w-4 shrink-0 mt-1" aria-hidden />
          <div className="min-w-0 space-y-1">
            <p className="font-medium break-words">{presented.problem}</p>
            {presented.fix ? (
              <p className="text-caption opacity-90 break-words">{presented.fix}</p>
            ) : null}
          </div>
        </div>
        {action || onRetry || onDismiss ? (
          <div className="flex flex-wrap items-center gap-2 shrink-0">
            {action}
            {onRetry ? (
              <Button variant="secondary" size="sm" onClick={onRetry}>
                <RefreshCw className="h-3.5 w-3.5" aria-hidden />
                Retry
              </Button>
            ) : null}
            {onDismiss ? (
              <Button variant="ghost" size="sm" aria-label="Dismiss error" onClick={onDismiss}>
                <X className="h-3.5 w-3.5" aria-hidden />
              </Button>
            ) : null}
          </div>
        ) : null}
      </div>

      <div className="pl-6 space-y-2">
        <button
          type="button"
          aria-expanded={detailsOpen}
          aria-controls={detailsId}
          onClick={() => setDetailsOpen((prev) => !prev)}
          className="inline-flex items-center gap-1 text-caption font-medium opacity-85 hover:opacity-100 underline-offset-4 hover:underline cursor-pointer"
        >
          {detailsOpen ? (
            <ChevronDown className="h-3.5 w-3.5" aria-hidden />
          ) : (
            <ChevronRight className="h-3.5 w-3.5" aria-hidden />
          )}
          Technical details
        </button>
        {detailsOpen ? (
          <div
            id={detailsId}
            className="rounded-sm border border-tone-danger-border/50 bg-surface-base/85 px-3 py-2 text-caption text-ink-body space-y-2"
          >
            <pre className="font-mono whitespace-pre-wrap break-words">
              {formatTechnicalDetails(presented.technical)}
            </pre>
            <div>
              <Button variant="secondary" size="sm" onClick={handleCopy}>
                {copied ? (
                  <Check className="h-3.5 w-3.5" aria-hidden />
                ) : (
                  <Copy className="h-3.5 w-3.5" aria-hidden />
                )}
                {copied ? "Copied" : "Copy details"}
              </Button>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  );
}

function isChunkLoadMessage(message: string): boolean {
  const low = message.toLowerCase();
  return (
    low.includes("failed to fetch dynamically imported module") ||
    low.includes("importing a module script failed") ||
    low.includes("error loading dynamically imported module") ||
    low.includes("unable to preload css") ||
    /loading (?:css )?chunk [\w-]+ failed/i.test(message)
  );
}

/** Returns true when `error` represents a failed dynamic module or CSS chunk fetch. */
export function isChunkLoadError(error: unknown): boolean {
  if (typeof error === "string") {
    return isChunkLoadMessage(error);
  }
  if (!(error instanceof Error)) {
    return false;
  }
  return error.name === "ChunkLoadError" || isChunkLoadMessage(error.message);
}

/**
 * Reloads once per cooldown window when a lazy route chunk fails to load, returning
 * true when a reload was triggered and false when the loop guard prevents another reload.
 */
export function tryChunkReloadRecovery(
  storage: Pick<Storage, "getItem" | "setItem"> | undefined = typeof window !== "undefined"
    ? window.sessionStorage
    : undefined,
  reload: () => void = () => window.location.reload(),
  now: number = Date.now(),
  currentHref: string = typeof window !== "undefined" ? window.location.href : "",
): boolean {
  if (!storage) {
    return false;
  }
  try {
    const raw = storage.getItem(CHUNK_RELOAD_STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as { at?: unknown; href?: unknown };
      if (
        typeof parsed.at === "number" &&
        parsed.href === currentHref &&
        now - parsed.at < CHUNK_RELOAD_COOLDOWN_MS
      ) {
        return false;
      }
    }
    storage.setItem(CHUNK_RELOAD_STORAGE_KEY, JSON.stringify({ at: now, href: currentHref }));
    reload();
    return true;
  } catch {
    return false;
  }
}

export function ErrorFallback({
  error,
  onRetry,
  onReload = () => window.location.reload(),
  reloading = false,
  insideRouter = false,
}: {
  error: unknown;
  onRetry?: () => void;
  onReload?: () => void;
  reloading?: boolean;
  insideRouter?: boolean;
}) {
  const chunkError = isChunkLoadError(error);
  const title = reloading
    ? "Reloading workspace…"
    : chunkError
      ? "This view needs a page reload"
      : "Something went wrong";
  const description = reloading
    ? "A newer build of the web bundle may be available. Reloading now."
    : chunkError
      ? "Yunta could not load a module for this view. Reload the page or return to Inbox."
      : "An unexpected error interrupted this view.";

  return (
    <main className="mx-auto w-full max-w-2xl px-4 py-12 space-y-5">
      <div className="space-y-2">
        <h1 className="text-title2 text-ink-primary">{title}</h1>
        <p className="text-body text-ink-muted">{description}</p>
      </div>
      {!reloading ? <ErrorBanner error={error} {...(onRetry ? { onRetry } : {})} /> : null}
      {!reloading ? (
        <div className="flex flex-wrap items-center gap-3">
          <Button variant="primary" size="sm" onClick={onReload}>
            <RefreshCw className="h-3.5 w-3.5" aria-hidden />
            Reload page
          </Button>
          {insideRouter ? (
            <Link
              to="/inbox"
              className="inline-flex items-center rounded-sm border border-border-default bg-surface-base px-3 py-1.5 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
            >
              Back to Inbox
            </Link>
          ) : (
            <a
              href="/inbox"
              className="inline-flex items-center rounded-sm border border-border-default bg-surface-base px-3 py-1.5 text-label font-medium text-ink-primary hover:bg-ctrl-highlight"
            >
              Back to Inbox
            </a>
          )}
        </div>
      ) : null}
    </main>
  );
}

interface ErrorBoundaryProps {
  children: ReactNode;
  onReset?: () => void;
  reloadOnChunkError?: () => boolean;
}

interface ErrorBoundaryState {
  hasError: boolean;
  error: unknown;
  reloading: boolean;
}

export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  override state: ErrorBoundaryState = {
    hasError: false,
    error: null,
    reloading: false,
  };

  static getDerivedStateFromError(error: unknown): ErrorBoundaryState {
    return {
      hasError: true,
      error,
      reloading: false,
    };
  }

  override componentDidCatch(error: unknown, _info: ErrorInfo): void {
    if (isChunkLoadError(error)) {
      const triggered = this.props.reloadOnChunkError
        ? this.props.reloadOnChunkError()
        : tryChunkReloadRecovery();
      if (triggered) {
        this.setState({ reloading: true });
      }
    }
  }

  private readonly handleReset = () => {
    this.setState({ hasError: false, error: null, reloading: false });
    this.props.onReset?.();
  };

  override render() {
    if (this.state.hasError) {
      return (
        <ErrorFallback
          error={this.state.error}
          reloading={this.state.reloading}
          onRetry={this.handleReset}
        />
      );
    }
    return this.props.children;
  }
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
