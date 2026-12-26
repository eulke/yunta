import { CheckCircle2, Copy, Download, TriangleAlert } from "lucide-react";
import { useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button } from "../../components/ui";
import { shortRunId } from "../../lib/format";
import { YuntaRpcError } from "../../protocol/client";
import type { Receipt, RunView } from "../../protocol/generated";
import { useRunReceipt, useRunVerify } from "../../protocol/queries";
import { ModelFigure } from "../models/ModelFigure";
import { conversations, type Figure, figureOf, plainFigure } from "../models/relay";

export function CopyValue({ value, label }: { value: string; label: string }) {
  const [result, setResult] = useState<{ value: string; ok: boolean }>();
  return (
    <span className="inline-flex flex-wrap items-center gap-2 max-w-full">
      <button
        type="button"
        title={`Copy ${label}`}
        className="flex items-center gap-1 min-h-10 text-label text-ink-muted hover:text-tone-accent-fg"
        onClick={async () => {
          try {
            await navigator.clipboard.writeText(value);
            setResult({ value, ok: true });
          } catch {
            setResult({ value, ok: false });
          }
        }}
      >
        {label}
        <Copy className="size-3.5" />
      </button>
      {result?.value === value && (
        <span role="status" className="text-caption">
          {result.ok ? (
            "Copied"
          ) : (
            <>
              Copy manually{" "}
              <textarea
                aria-label="Copy manually"
                className="max-w-full bg-surface-subtle"
                readOnly
                value={value}
                onFocus={(e) => e.target.select()}
              />
            </>
          )}
        </span>
      )}
    </span>
  );
}
/** Who answered in its conversations, each figure once: many of a run share one. */
function figuresOf({ sessions = [] }: Receipt): Map<string, Figure> {
  const figures = conversations(sessions).map(figureOf);
  return new Map(
    figures.map((figure) => {
      const marks = figure.parts.map(({ cli }) => cli).join();
      return [`${marks} ${plainFigure(figure)}`, figure];
    }),
  );
}
export function RunReceipt({ run }: { run: RunView }) {
  const query = useRunReceipt(run.id);
  const verify = useRunVerify(run.id, query.isSuccess);
  const receipt = query.data;
  if (query.isLoading) return <LoadingSkeleton rows={3} label="Loading receipt" />;
  if (query.isError) {
    if (!run.receipt && query.error instanceof YuntaRpcError && query.error.code === "not_found")
      return (
        <div>
          <h2 className="font-semibold">No receipt yet</h2>
          <p className="text-ink-muted text-label">
            A receipt records delivery evidence when available.
          </p>
          <Button onClick={() => void query.refetch()}>Check again</Button>
        </div>
      );
    return (
      <div>
        <h2 className="font-semibold">Could not read this receipt</h2>
        <ErrorBanner error={query.error} onRetry={() => void query.refetch()} />
      </div>
    );
  }
  if (!receipt) return null;
  const report = verify.data;
  const failed = report?.ok === false && !verify.isFetching && !verify.isError;
  const ok = report?.ok && !verify.isFetching && !verify.isError;
  const json = JSON.stringify(receipt, null, 2);
  const diagnostic = report?.reasons.join("\n");
  const models = [...figuresOf(receipt)];
  return (
    <section className="min-w-0 max-w-full space-y-4 [overflow-wrap:anywhere]">
      <div role="status" className="space-y-2">
        <h2 className="flex items-center gap-2 text-title2">
          {ok ? (
            <CheckCircle2 className="size-5 shrink-0 text-tone-success-fg" />
          ) : failed ? (
            <TriangleAlert className="size-5 shrink-0 text-tone-danger-fg" />
          ) : null}
          {verify.isFetching
            ? "Verifying receipt…"
            : verify.isError
              ? "Verification unavailable"
              : ok
                ? "Verified receipt"
                : failed
                  ? "Verification failed"
                  : "Receipt recorded"}
        </h2>
        <p className="text-body">
          {receipt.delivered_commit ? `Commit ${receipt.delivered_commit} · ` : ""}Through event{" "}
          {receipt.through} · {new Date(receipt.created_at).toLocaleString()}
        </p>
        <p className="text-label text-ink-muted">
          Verification compares the recorded evidence with the run history through this event.
        </p>
      </div>
      {verify.isError ? <ErrorBanner error={verify.error} /> : null}
      {failed && (
        <>
          <p className="text-tone-danger-fg">
            Keep this receipt unverified. A change in the event format can also cause a log
            mismatch. Compare the recorded evidence and the version that issued this receipt before
            drawing conclusions.
          </p>
          <ul className="space-y-2">
            {report?.reasons.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
          {diagnostic ? <CopyValue value={diagnostic} label="Copy diagnostic" /> : null}
        </>
      )}
      {(failed || verify.isError) && (
        <Button disabled={verify.isFetching} onClick={() => void verify.refetch()}>
          Retry verification
        </Button>
      )}
      {models.length > 0 ? (
        <div>
          <h3 className="font-semibold">Models</h3>
          <ul className="space-y-1">
            {models.map(([key, figure]) => (
              <li key={key} className="flex flex-wrap items-center gap-x-2.5">
                <ModelFigure of={figure} />
                {figure.label ? (
                  <>
                    {" "}
                    <span className="text-ink-muted">{figure.label}</span>
                  </>
                ) : null}
              </li>
            ))}
          </ul>
        </div>
      ) : null}
      {receipt.accepted_without_evidence?.length ? (
        <div>
          <h3 className="font-semibold">Accepted without evidence</h3>
          {receipt.accepted_without_evidence.map((entry) => (
            <p key={`${entry.node}:${entry.task}:${entry.criterion}`}>
              {entry.node} · {entry.criterion} · {entry.reason} · {entry.accepted_by}
            </p>
          ))}
        </div>
      ) : null}
      <div className="flex flex-wrap gap-x-4 items-center">
        <CopyValue label="Copy digest" value={receipt.log_digest} />
        <CopyValue label="Copy JSON" value={json} />
        <Button
          onClick={() => {
            const url = URL.createObjectURL(new Blob([json], { type: "application/json" }));
            const link = document.createElement("a");
            link.href = url;
            link.download = `yunta-receipt-${shortRunId(run.id)}.json`;
            link.click();
            URL.revokeObjectURL(url);
          }}
        >
          <Download className="size-4" />
          Download
        </Button>
      </div>
      <details className="min-w-0">
        <summary className="cursor-pointer py-2 text-label font-medium">
          Recorded digest and JSON
        </summary>
        <p className="font-mono text-code break-all">{receipt.log_digest}</p>
        <pre className="mt-3 rounded-md bg-surface-subtle p-3 overflow-auto max-w-full text-code">
          {json}
        </pre>
      </details>
    </section>
  );
}
