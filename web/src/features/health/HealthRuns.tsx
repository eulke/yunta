import { Link } from "@tanstack/react-router";
import { ChevronRight } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Stands } from "../../components/count/Sign";
import { UsageMeter } from "../../components/UsageMeter";
import { Button, ModalDialog } from "../../components/ui";
import { decodeUlidTimestampMs, shortRunId } from "../../lib/format";
import { counted } from "../../lib/words";
import type { RunView } from "../../protocol/generated";
import { runStands } from "../runs/runView";
import { extractProjectName } from "./healthData";
import {
  contributes,
  dateLabel,
  display,
  type Metric,
  metrics,
  totals,
  unpricedNote,
  usedBy,
} from "./healthHistory";
import { totalRepeats } from "./RepeatVisits";

export interface Inspection {
  title: string;
  runs: RunView[];
  metric?: Metric;
}

export type InspectionPosition = {
  page: number;
  all: boolean;
  pending: boolean;
  costOrder: boolean;
  id: string;
};
export function HealthRuns({
  position,
  remember,
  selection,
  denied,
  close,
}: {
  selection: Inspection;
  position?: InspectionPosition | undefined;
  remember?: (position: InspectionPosition) => void;
  denied: Set<string>;
  close: () => void;
}) {
  const [page, setPage] = useState(position?.page ?? 0);
  const [all, setAll] = useState(position?.all ?? false);
  const [pending, setPending] = useState(position?.pending ?? false);
  const [costOrder, setCostOrder] = useState(position?.costOrder ?? false);
  const origin = useRef<HTMLAnchorElement>(null);
  useEffect(() => {
    if (!position) return;
    const frame = requestAnimationFrame(() => origin.current?.focus());
    return () => cancelAnimationFrame(frame);
  }, [position]);
  const { runs, metric } = selection;
  const matching = metric ? runs.filter((run) => contributes(metric, run)) : runs;
  const excluded = runs.length - matching.length;
  const scope = all ? runs : matching;
  const found = scope.filter((r) => !pending || r.status === "waiting" || r.status === "stopped");
  const economic = !denied.has("economics");
  const rows =
    costOrder && economic
      ? found
          .map((run) => ({ run, used: usedBy([run]) }))
          .sort((a, b) => b.used.cost - a.used.cost || b.used.tokens - a.used.tokens)
          .map(({ run }) => run)
      : found;
  const stats = totals(scope, denied);
  const unpriced = unpricedNote(stats.used?.unpriced);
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
            {display("cost", stats.cost)} across {counted(scope.length, "run", "runs")} ·{" "}
            {stats.delivered ? `${display("unit", stats.unit)} per delivery` : "No deliveries"}
            {unpriced ? (
              <>
                <br />
                {unpriced}
              </>
            ) : null}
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
            const visits = denied.has("quality_rework") ? 0 : totalRepeats(run.repeat_visits);
            return (
              <li key={run.id}>
                <Link
                  ref={position?.id === run.id ? origin : undefined}
                  to="/runs/$runId"
                  params={{ runId: run.id }}
                  onClick={() => remember?.({ page: index, all, pending, costOrder, id: run.id })}
                >
                  <span>
                    <strong>
                      {shortRunId(run.id)} · {run.workflow}
                    </strong>
                    <small>
                      {extractProjectName(run)}
                      {time !== null ? ` · ${dateLabel(time)}` : ""}
                      {visits ? ` · ${counted(visits, "repeat visit", "repeat visits")}` : ""}
                    </small>
                  </span>
                  {economic && run.usage.meter ? (
                    <span className="health-run-usage">
                      <UsageMeter of={run.usage.meter} />
                    </span>
                  ) : null}
                  <span className="health-run-state">
                    <Stands of={runStands(run)} />
                  </span>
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
