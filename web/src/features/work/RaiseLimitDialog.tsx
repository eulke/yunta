// Raises a limit of a stopped run. The daemon says every amount and what each would leave: the
// dialog sends a person's text as they wrote it and never works out a number.

import { useId, useState } from "react";
import { ErrorBanner } from "../../components/StateNotice";
import { UsageMeter } from "../../components/UsageMeter";
import { Button, ModalDialog } from "../../components/ui";
import { shortRunId } from "../../lib/format";
import {
  CAP_KINDS,
  type CapKind,
  RUN_ONLY_CAP_KINDS,
  type RunGrantParams,
  type RunView,
} from "../../protocol/generated";
import { useGrantPreview } from "../../protocol/queries";
import { limitToRaise } from "../runs/runView";

const LIMIT_NAMES: Record<CapKind, string> = {
  cost: "Cost of the run",
  tokens: "Tokens of the run",
  session_cost: "Cost of one session",
  session_tokens: "Tokens of one session",
  wall_time: "Wall time",
  visits: "Visits of the run",
  memory: "Memory",
  processes: "Processes",
  disk: "Disk space",
};

const VISITS = { cap: "visits" as CapKind, node: "" };

const field =
  "mt-1 w-full min-h-11 sm:min-h-10 rounded-sm border border-border-default bg-surface-base px-2.5 py-1.5 text-body text-ink-primary";

export function RaiseLimitDialog({
  run,
  blocker,
  mayGrant,
  isGranting,
  error,
  onGrant,
  onClose,
}: {
  run: RunView;
  /** Why nothing can be granted yet, as when the run changed under the dialog. */
  blocker: string | undefined;
  mayGrant: boolean;
  isGranting: boolean;
  error: unknown;
  onGrant: (grant: RunGrantParams) => void;
  onClose: () => void;
}) {
  const form = useId();
  // Every run has a limit of visits.
  const [{ cap, node }, setLimit] = useState(() => limitToRaise(run) ?? VISITS);
  // A proposal can fill an untouched field. Once the caret is there, even an empty value belongs to the user.
  const [chosen, setChosen] = useState<string | null>(null);

  // A limit that is the run's alone rises for the whole run; the daemon refuses a step for it.
  const takesStep = !(RUN_ONLY_CAP_KINDS as readonly CapKind[]).includes(cap);
  const scope = { run_id: run.id, cap, ...(takesStep && node ? { node } : {}) };
  const proposal = useGrantPreview(scope);
  const choices = proposal.data?.choices ?? [];
  const text = chosen ?? proposal.data?.amount ?? "";
  const amount = text.trim();
  const tapped = choices.find((choice) => choice.amount === amount);
  const written = useGrantPreview({ ...scope, text: amount }, amount !== "" && !tapped);
  const outcome = written.data?.written;
  const grants = tapped ?? (outcome?.kind === "grants" ? outcome : undefined);
  const refusal = !tapped && outcome?.kind === "refused" ? outcome.reason : null;
  const ready = mayGrant && !blocker && grants !== undefined && !isGranting;

  return (
    <ModalDialog
      open
      dismissDisabled={isGranting}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      title={`Raise a limit of ${shortRunId(run.id)}`}
      footer={
        <>
          <Button variant="secondary" disabled={isGranting} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" form={form} variant="primary" disabled={!ready}>
            {grants?.label ?? "Raise the limit"}
          </Button>
        </>
      }
    >
      <form
        id={form}
        className="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          if (ready) onGrant({ ...scope, amount });
        }}
      >
        <label className="block">
          <span className="text-label text-ink-primary">Limit</span>
          <select
            value={cap}
            onChange={(e) => {
              setLimit({ cap: e.target.value as CapKind, node: "" });
              setChosen(null);
            }}
            className={field}
          >
            {CAP_KINDS.map((kind) => (
              <option key={kind} value={kind}>
                {LIMIT_NAMES[kind]}
              </option>
            ))}
          </select>
        </label>
        {takesStep ? (
          <label className="block">
            <span className="text-label text-ink-primary">Step</span>
            <select
              value={node}
              onChange={(e) => {
                setLimit({ cap, node: e.target.value });
                setChosen(null);
              }}
              className={field}
            >
              <option value="">The whole run</option>
              {run.route.nodes.map(({ path }) => (
                <option key={path} value={path}>
                  {path}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        {proposal.error ? <ErrorBanner error={proposal.error} /> : null}
        {choices.length > 0 ? (
          <fieldset className="flex flex-wrap gap-2">
            <legend className="sr-only">Amounts to add</legend>
            {choices.map((choice) => (
              <Button
                key={choice.amount}
                aria-pressed={choice.amount === amount}
                className="tabular-nums aria-pressed:border-ctrl-selected-border aria-pressed:bg-ctrl-selected"
                onClick={() => setChosen(choice.amount)}
              >
                {choice.amount}
              </Button>
            ))}
          </fieldset>
        ) : null}
        <label className="block">
          <span className="text-label text-ink-primary">Amount to add</span>
          <input
            type="text"
            autoComplete="off"
            aria-invalid={refusal !== null}
            value={text}
            onFocus={() => setChosen(text)}
            onChange={(e) => setChosen(e.target.value)}
            className={field}
          />
        </label>
        <div className="space-y-2 text-label" role="status">
          {blocker ? (
            <p className="text-tone-warning-fg">{blocker}</p>
          ) : refusal !== null ? (
            <p className="text-tone-danger-fg">{refusal}</p>
          ) : grants ? (
            <>
              <p className="text-ink-primary">{grants.line}</p>
              <UsageMeter of={grants.then} name="Used after it" />
            </>
          ) : null}
        </div>
        {written.error || error ? <ErrorBanner error={error ?? written.error} /> : null}
        <p className="text-label text-ink-muted">
          The run stays stopped. Resume it when you are ready.
        </p>
      </form>
    </ModalDialog>
  );
}
