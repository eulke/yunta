import { CheckCircle2, Download, TriangleAlert } from "lucide-react";
import { memo } from "react";
import { ErrorBanner } from "../../../components/StateNotice";
import { shortRunId } from "../../../lib/format";
import { YuntaRpcError } from "../../../protocol/client";
import type { Receipt, RunView } from "../../../protocol/generated";
import { useRunReceipt, useRunVerify } from "../../../protocol/queries";
import { CopyValue } from "../CopyValue";
import { Reading } from "../evidence/Reading";

/** What the run signs about what it delivered, and whether the record still says the same. */
export const ReceiptSection = memo(function ReceiptSection({ run }: { run: RunView }) {
  const query = useRunReceipt(run.id);
  const { error } = query;
  if (!run.receipt && error instanceof YuntaRpcError && error.code === "not_found") {
    return (
      <section>
        <h3>No receipt yet</h3>
        <p>The run issues one when it delivers.</p>
        <button type="button" className="run-button run-small" onClick={() => void query.refetch()}>
          Check again
        </button>
      </section>
    );
  }
  return (
    <Reading query={query} what="the receipt">
      {(receipt) => <Issued run={run} receipt={receipt} />}
    </Reading>
  );
});

function Issued({ run, receipt }: { run: RunView; receipt: Receipt }) {
  const verify = useRunVerify(run.id);
  const { data: report, isFetching, isError } = verify;
  // Without a connection it waits to ask, and a report from before it asks again proves nothing.
  const holds = isFetching || isError ? undefined : report?.ok;
  const json = JSON.stringify(receipt, null, 2);
  const reasons = report?.reasons ?? [];
  const { accepted_without_evidence: accepted = [], target } = receipt;
  const heading =
    isError && !isFetching
      ? "Could not verify the receipt"
      : holds === undefined
        ? "Verifying the receipt…"
        : holds
          ? "Verified receipt"
          : "The receipt does not verify";
  return (
    <>
      <section>
        <div role="status">
          <h3 className="run-verdict" data-holds={holds}>
            {holds === true ? <CheckCircle2 aria-hidden /> : null}
            {holds === false ? <TriangleAlert aria-hidden /> : null}
            {heading}
          </h3>
        </div>
        <p>
          {receipt.delivered_commit ? `Commit ${receipt.delivered_commit} · ` : ""}through event{" "}
          {receipt.through} · {new Date(receipt.created_at).toLocaleString()}
        </p>
        <p className="run-quiet">
          Verifying compares what it recorded with the history of the run up to that event.
        </p>
        {isError ? <ErrorBanner error={verify.error} /> : null}
        {holds === false ? (
          <>
            <p className="run-line" data-tone="bad">
              Keep it as unverified. A change of the format of the events also breaks the match, so
              compare what it recorded, and the version that issued it, before you conclude
              anything.
            </p>
            <ul className="run-items">
              {reasons.map((reason) => (
                <li key={reason}>{reason}</li>
              ))}
            </ul>
          </>
        ) : null}
        <div className="run-acts">
          {holds === false || isError ? (
            <button
              type="button"
              className="run-button run-small"
              aria-disabled={isFetching}
              onClick={() => void verify.refetch()}
            >
              Verify again
            </button>
          ) : null}
          {holds === false && reasons.length > 0 ? (
            <CopyValue label="Copy diagnostic" value={reasons.join("\n")} />
          ) : null}
          <CopyValue label="Copy digest" value={receipt.log_digest} />
          <CopyValue label="Copy JSON" value={json} />
          <button
            type="button"
            className="run-button run-small"
            onClick={() => download(`yunta-receipt-${shortRunId(run.id)}.json`, json)}
          >
            <Download aria-hidden />
            Download
          </button>
        </div>
      </section>
      {accepted.length > 0 ? (
        <section>
          <h3>Accepted without evidence</h3>
          <ul className="run-items">
            {accepted.map(({ node, task, criterion, reason, accepted_by: by }) => (
              <li key={`${node}:${task}:${criterion}`}>
                {node} · {criterion} · {reason} · {by}
              </li>
            ))}
          </ul>
        </section>
      ) : null}
      <Paths title="Paths it audited" paths={(target ?? run.target)?.changed_paths} />
      <Paths title="Attempts it rejected" paths={(target ?? run.target)?.rejected_paths} />
      <section>
        <h3>Its digest and its JSON</h3>
        <p>
          <code>{receipt.log_digest}</code>
        </p>
        <pre className="run-output">{json}</pre>
      </section>
    </>
  );
}

/** Paths of the tree, one by line. Nothing when there are none. */
export function Paths({ title, paths }: { title: string; paths: string[] | undefined }) {
  if (!paths?.length) return null;
  return (
    <section>
      <h3>
        {title} <span>{paths.length}</span>
      </h3>
      <ul className="run-items">
        {paths.map((path) => (
          <li key={path}>
            <code>{path}</code>
          </li>
        ))}
      </ul>
    </section>
  );
}

function download(name: string, text: string): void {
  const url = URL.createObjectURL(new Blob([text], { type: "application/json" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.click();
  URL.revokeObjectURL(url);
}
