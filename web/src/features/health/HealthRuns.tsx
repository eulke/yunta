import { Link } from "@tanstack/react-router";
import { ChevronRight } from "lucide-react";
import { useState } from "react";
import { Button, ModalDialog } from "../../components/ui";
import { decodeUlidTimestampMs, formatTokens, shortRunId } from "../../lib/format";
import type { RunView } from "../../protocol/generated";
import { extractProjectName } from "./healthData";
import {
  baselineCents,
  contributes,
  dateLabel,
  display,
  extraVisits,
  type Metric,
  metrics,
  totals,
} from "./healthHistory";

export interface Inspection {
  title: string;
  runs: RunView[];
  metric?: Metric;
}

export function HealthRuns({
  selection,
  denied,
  close,
}: {
  selection: Inspection;
  denied: Set<string>;
  close: () => void;
}) {
  const [page, setPage] = useState(0);
  const [all, setAll] = useState(false);
  const [pending, setPending] = useState(false);
  const [costOrder, setCostOrder] = useState(false);
  const { runs, metric } = selection;
  const matching = metric ? runs.filter((run) => contributes(metric, run)) : runs;
  const excluded = runs.length - matching.length;
  const scope = all ? runs : matching;
  const rows = scope.filter((r) => !pending || r.status === "waiting" || r.status === "stopped");
  const economic = !denied.has("economics");
  if (costOrder && economic) rows.sort((a, b) => b.usage.weighted_tokens - a.usage.weighted_tokens);
  const stats = totals(scope, denied);
  const pages = Math.ceil(rows.length / 12);
  const index = Math.max(0, Math.min(page, pages - 1));
  return (
    <ModalDialog
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title={selection.title}
      description={`${rows.length} matching ${rows.length === 1 ? "run" : "runs"}`}
    >
      <div className="health-runs">
        {metric && (
          <p>
            {metrics[metric][0]}
            {metric === "rate" || metric === "median" ? " · Finished runs only" : ""}
          </p>
        )}
        {excluded > 0 && (
          <button
            type="button"
            onClick={() => {
              setAll(!all);
              setPage(0);
            }}
          >
            {all ? "Only matching runs" : `Include ${excluded} outside the calculation`}
          </button>
        )}
        {economic && (
          <p>
            {display("cost", stats.cost)} across {scope.length} runs ·{" "}
            {stats.delivered ? `${display("unit", stats.unit)} per delivery` : "No deliveries"}
            <br />
            Estimates use $3 per million weighted tokens.
          </p>
        )}
        <div className="flex flex-wrap gap-2">
          <Button
            size="sm"
            aria-pressed={pending}
            onClick={() => {
              setPending(!pending);
              setPage(0);
            }}
          >
            {pending ? "All statuses" : "Needs intervention"}
          </Button>
          {economic && (
            <Button
              size="sm"
              aria-pressed={costOrder}
              onClick={() => {
                setCostOrder(!costOrder);
                setPage(0);
              }}
            >
              {costOrder ? "Original order" : "Highest cost first"}
            </Button>
          )}
        </div>
        {rows.length === 0 && <p role="status">No matching runs in this selection.</p>}
        <ul>
          {rows.slice(index * 12, index * 12 + 12).map((run) => {
            const time = decodeUlidTimestampMs(run.id);
            const visits = denied.has("quality_rework") ? null : extraVisits(run);
            return (
              <li key={run.id}>
                <Link to="/runs/$runId" params={{ runId: run.id }}>
                  <span>
                    <strong>
                      {shortRunId(run.id)} · {run.workflow}
                    </strong>
                    <small>
                      {extractProjectName(run)}
                      {time !== null ? ` · ${dateLabel(time)}` : ""}
                      {visits ? ` · ${visits} extra visits` : ""}
                    </small>
                    {economic && (
                      <small>
                        {display("cost", baselineCents(run.usage.weighted_tokens))} ·{" "}
                        {formatTokens(run.usage.weighted_tokens)} weighted tokens
                      </small>
                    )}
                  </span>
                  <span>{(run.outcome ?? run.status).replaceAll("_", " ")}</span>
                  <ChevronRight size={14} />
                </Link>
              </li>
            );
          })}
        </ul>
        {pages > 1 && (
          <div className="flex items-center justify-between">
            <Button size="sm" disabled={!index} onClick={() => setPage(index - 1)}>
              Previous
            </Button>
            <span aria-live="polite">
              {index + 1} / {pages}
            </span>
            <Button size="sm" disabled={index === pages - 1} onClick={() => setPage(index + 1)}>
              Next
            </Button>
          </div>
        )}
      </div>
    </ModalDialog>
  );
}
