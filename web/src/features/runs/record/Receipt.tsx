import { CheckCircle2, Download, TriangleAlert } from "lucide-react";
import { memo } from "react";
import { ErrorBanner } from "../../../components/StateNotice";
import { shortRunId } from "../../../lib/format";
import { YuntaRpcError } from "../../../protocol/client";
import type { Receipt, RunView } from "../../../protocol/generated";
import { useRunReceipt, useRunVerify } from "../../../protocol/queries";
import { ExplainedFigure } from "../../models/ModelFigure";
import { conversations, type Figure, figureOf, plainFigure } from "../../models/relay";
import { CopyValue } from "../CopyValue";
import { Reading } from "../evidence/Reading";
import { Lines } from "../Lines";
import {
  acceptedSays,
  diagnosticOf,
  type ReceiptStanding,
  receiptCovers,
  receiptExplains,
  receiptSays,
  SENTENCES,
} from "../recordWords";

/** What the run signs about what it delivered, and whether the record still says the same. */
export const ReceiptSection = memo(function ReceiptSection({ run }: { run: RunView }) {
  const query = useRunReceipt(run.id);
  const { error } = query;
  if (!run.receipt && error instanceof YuntaRpcError && error.code === "not_found") {
    return (
      <section>
        <h3>{SENTENCES.no_receipt}</h3>
        <p>{SENTENCES.receipt_comes}</p>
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
  const standing: ReceiptStanding =
    isError && !isFetching
      ? "unavailable"
      : holds === undefined
        ? "checking"
        : holds
          ? "verified"
          : "failed";
  return (
    <>
      <section>
        <div role="status">
          <h3 className="run-verdict" data-holds={holds}>
            {holds === true ? <CheckCircle2 aria-hidden /> : null}
            {holds === false ? <TriangleAlert aria-hidden /> : null}
            {receiptSays(standing)}
          </h3>
        </div>
        <p>
          {receiptCovers(receipt)} · {new Date(receipt.created_at).toLocaleString()}
        </p>
        <p className="run-quiet">{SENTENCES.verifying}</p>
        {isError ? <ErrorBanner error={verify.error} /> : null}
        <Lines lines={receiptExplains(standing)} />
        {holds === false ? (
          <ul className="run-items">
            {reasons.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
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
            <CopyValue label="Copy diagnostic" value={diagnosticOf(run, reasons)} />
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
            {accepted.map((one) => (
              <li key={`${one.node}:${one.task}:${one.criterion}`}>{acceptedSays(one)}</li>
            ))}
          </ul>
        </section>
      ) : null}
      <Models receipt={receipt} />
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

/** Who answered in the conversations of the run, each figure once: many of them share one. */
function Models({ receipt: { sessions = [] } }: { receipt: Receipt }) {
  if (sessions.length === 0) return null;
  const figures = new Map<string, Figure>();
  for (const conversation of conversations(sessions)) {
    const figure = figureOf(conversation);
    const marks = figure.parts.map(({ cli }) => cli).join();
    figures.set(`${marks} ${plainFigure(figure)}`, figure);
  }
  return (
    <section>
      <h3>Models</h3>
      <ul className="run-items">
        {[...figures].map(([key, figure]) => (
          <li key={key}>
            <ExplainedFigure of={figure} />
          </li>
        ))}
      </ul>
    </section>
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
