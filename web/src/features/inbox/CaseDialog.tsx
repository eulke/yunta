import { Link, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { ErrorBanner, LoadingSkeleton } from "../../components/StateNotice";
import { Button, ModalDialog } from "../../components/ui";
import { formatStopReason, shortRunId } from "../../lib/format";
import { hasMinimumRole } from "../../protocol/client";
import {
  useDecision,
  useDecisionMutations,
  useRun,
  useRunTopicSubscription,
  useRunVerify,
  useWorkspaceAccess,
} from "../../protocol/queries";
import { ContinueWith, type NextPick } from "../models/ContinueWith";
import {
  caseTitle,
  continueEffect,
  failureDetail,
  failureWords,
  type InboxCase,
  recoveryEffect,
} from "./inbox";

export function CaseDialog({
  item,
  live,
  close,
  choose,
  cases,
  onCloseAutoFocus,
}: {
  item: InboxCase;
  live: boolean;
  close: () => void;
  choose: (next: InboxCase) => void;
  cases: InboxCase[];
  onCloseAutoFocus?: ((event: Event) => void) | undefined;
}) {
  return <Incident key={item.key} {...{ item, live, close, choose, cases, onCloseAutoFocus }} />;
}

function Incident({
  item,
  live,
  close,
  choose,
  cases,
  onCloseAutoFocus,
}: Parameters<typeof CaseDialog>[0]) {
  const navigate = useNavigate();
  const [verify, setVerify] = useState(false);
  const [pending, setPending] = useState<{
    option: string;
    revision: number;
    id: string;
    /** The model a retry goes on with. */
    next?: NextPick;
  } | null>(null);
  const { id } = item.run;
  const current = useRun(id);
  const run = current.data ?? item.run;
  useRunTopicSubscription(id, false, run.revision);
  const open =
    run.decisions.find((d) => d.open && d.kind === "failure" && d.id === item.decision?.id) ??
    run.decisions.find((d) => d.open && d.kind === "failure");
  const decision = useDecision({ run_id: id, decision_id: open?.id ?? "" }, !!open);
  const { resolveDecision } = useDecisionMutations();
  const verification = useRunVerify(id, verify && !!run.receipt);
  const { role, canApproveActiveProject, canStart } = useWorkspaceAccess(true, { run });
  const eligible =
    canApproveActiveProject && hasMinimumRole(role, "approver") && open?.can_resolve !== false;
  const busy = resolveDecision.isPending;
  const stale = pending && (pending.revision !== run.revision || pending.id !== open?.id);
  const allowed =
    eligible &&
    live &&
    !!current.data &&
    !current.isError &&
    !decision.isError &&
    decision.data?.open &&
    !busy;
  const latestFailure = run.failures?.findLast((f) => f.node === open?.node);
  const menu = decision.data?.menu.filter((m) => m.offered) ?? [];
  const stoppedOn = eligible ? decision.data?.stopped_on : undefined;
  const failed = decision.data ? failureWords(decision.data.question) : null;
  const action = (option: string) =>
    option === "retry" ? "Retry step" : option === "stop" ? "Stop run" : option;
  const submit = () => {
    if (!allowed || !pending || stale || !menu.some((m) => m.option === pending.option)) return;
    resolveDecision.mutate(
      {
        run_id: id,
        decision_id: pending.id,
        option: pending.option,
        expected_revision: pending.revision,
        text: null,
        ...(pending.next?.pick ? { model: pending.next.pick } : {}),
      },
      {
        onSuccess: () => setPending(null),
        onError: () => {
          setPending(null);
          void current.refetch();
        },
      },
    );
  };
  const ask = (option: string, next?: NextPick) => {
    if (open) setPending({ id: open.id, revision: run.revision, option, ...(next && { next }) });
  };
  const goesOn = !!stoppedOn && menu.some((m) => m.option === "retry");
  const options = menu.map((entry) => (
    <Button
      key={entry.option}
      variant={goesOn || entry.option === "stop" ? "secondary" : "primary"}
      disabled={!allowed}
      onClick={() => ask(entry.option)}
    >
      {action(entry.option)}…
    </Button>
  ));
  const details = (
    <Link
      to="/runs/$runId"
      params={{ runId: id }}
      onClick={close}
      className="text-label text-tone-accent-fg underline"
    >
      Open run details
    </Link>
  );
  return (
    <ModalDialog
      {...(onCloseAutoFocus ? { onCloseAutoFocus } : {})}
      open
      onOpenChange={(next) => {
        if (!next) close();
      }}
      dismissDisabled={busy}
      title={
        run.receipt
          ? run.corrects
            ? "Correction complete"
            : "Run complete"
          : run.status === "stopped"
            ? "Run stopped"
            : open
              ? "Review a failed step"
              : "Run update"
      }
      description={[
        run.target?.workspace,
        run.target?.project_id ?? run.project,
        run.workflow,
        shortRunId(id),
      ]
        .filter(Boolean)
        .join(" · ")}
      footer={
        <>
          <Button variant="secondary" disabled={busy} onClick={close}>
            Back to my work
          </Button>
          {details}
        </>
      }
    >
      <div className="space-y-4 text-body [overflow-wrap:anywhere]">
        {!live ? (
          <p role="alert">Reconnecting. Review the current state before confirming.</p>
        ) : null}
        {current.isError ? (
          <ErrorBanner error={current.error} onRetry={() => void current.refetch()} />
        ) : null}
        {run.corrects ? <p>Correction for {shortRunId(run.corrects)}</p> : null}
        {run.failures?.length ? (
          <ol className="divide-y divide-border-subtle rounded-sm border border-border-subtle px-3">
            {run.failures.map((f) => (
              <li key={`${f.node}:${f.visit}:${f.at}`} className="py-2 text-label">
                <strong>{f.node}</strong> · Attempt {f.visit} · {f.kind.replaceAll("_", " ")}
                {f.exit_code != null ? ` · Exit ${f.exit_code}` : ""} ·{" "}
                {new Date(f.at).toLocaleTimeString()}
              </li>
            ))}
          </ol>
        ) : null}
        {open ? (
          <div className="space-y-3">
            <h3 className="font-semibold">{failureDetail(run, open.node)}</h3>
            {decision.isLoading ? (
              <LoadingSkeleton rows={2} label="Reading recovery options" />
            ) : null}
            {decision.isError ? (
              <ErrorBanner error={decision.error} onRetry={() => void decision.refetch()} />
            ) : null}
            {!eligible ? (
              <p role="status">An eligible approver must decide. You can still inspect the run.</p>
            ) : null}
            {failed ? <p className="font-semibold">{failed.heading}</p> : null}
            {failed?.text ? <p className="whitespace-pre-line">{failed.text}</p> : null}
            {stale ? <p role="alert">The decision changed. Review the current options.</p> : null}
            {pending && !stale ? (
              <div className="space-y-3">
                <p role="status">
                  {pending.next
                    ? continueEffect(
                        stoppedOn?.step ?? open.node,
                        pending.next.words,
                        run.status === "stopped",
                      )
                    : recoveryEffect(pending.option, run.status === "stopped")}
                </p>
                {!latestFailure ? (
                  <p role="alert">The diagnostic is unavailable. Check the run before deciding.</p>
                ) : null}
                <div className="flex flex-wrap gap-2">
                  <Button variant="secondary" onClick={() => setPending(null)} disabled={busy}>
                    Cancel
                  </Button>
                  {!latestFailure ? (
                    <Button variant="secondary" onClick={() => void current.refetch()}>
                      Refresh diagnostic
                    </Button>
                  ) : null}
                  <Button
                    disabled={!allowed}
                    variant={pending.option === "stop" ? "danger" : "primary"}
                    onClick={submit}
                  >
                    {busy
                      ? "Submitting…"
                      : (pending.next ? "Continue" : action(pending.option)) +
                        (!latestFailure ? " without diagnostic" : "")}
                  </Button>
                </div>
              </div>
            ) : goesOn && stoppedOn ? (
              <ContinueWith
                stoppedOn={stoppedOn}
                disabled={!allowed}
                verb="Continue…"
                onContinue={(next) => ask("retry", next)}
              >
                {options}
              </ContinueWith>
            ) : (
              <div className="flex flex-wrap gap-2">{options}</div>
            )}
            {resolveDecision.isError ? <ErrorBanner error={resolveDecision.error} /> : null}
          </div>
        ) : run.status === "stopped" ? (
          <>
            <p>{formatStopReason(run.stop_reason)}. Open the run to inspect recovery options.</p>
            {canStart && hasMinimumRole(role, "runner") ? (
              <Button
                disabled={!live || current.isError}
                onClick={() => {
                  close();
                  void navigate({ to: "/new", search: { corrects: id } });
                }}
              >
                Prepare correction
              </Button>
            ) : null}
          </>
        ) : run.receipt ? (
          <div className="space-y-3">
            <p>Receipt recorded. Verification checks the event history.</p>
            {verify && verification.data ? (
              <p role="status">
                {verification.data.ok
                  ? "Receipt verified"
                  : verification.data.reasons.join(" · ") || "Verification failed"}
              </p>
            ) : null}
            {verification.isError ? <ErrorBanner error={verification.error} /> : null}
            <Button
              disabled={!live || verification.isFetching}
              onClick={() => (verify ? void verification.refetch() : setVerify(true))}
            >
              Verify receipt
            </Button>
          </div>
        ) : (
          <p role="status">
            Current state · {run.status}.{" "}
            {run.status === "waiting"
              ? "Open the run to review the next decision."
              : "The run updates here."}
          </p>
        )}
        {cases
          .filter((c) => c.run.id !== id)
          .map((c) => (
            <button
              type="button"
              className="block text-label text-tone-accent-fg"
              disabled={busy}
              key={c.key}
              onClick={() => choose(c)}
            >
              {caseTitle(c)}
            </button>
          ))}
      </div>
    </ModalDialog>
  );
}
