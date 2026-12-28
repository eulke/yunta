import { ArrowLeft, ArrowRight, ChartLine, ChevronRight, Eye, EyeOff, Table2 } from "lucide-react";
import { useMemo, useState } from "react";
import { Button } from "../../components/ui";
import { useTheme } from "../../lib/theme";
import type { RunView } from "../../protocol/generated";
import { EChartsBox, type EChartsOption } from "./EChartsBox";
import type { Inspection } from "./HealthRuns";
import {
  DAY_MS,
  dateLabel,
  delta,
  display,
  intervals,
  type Metric,
  metrics,
  type Report,
} from "./healthHistory";

export function Change({
  metric,
  value,
  previous,
}: {
  metric: Metric;
  value: number | null;
  previous: number | null;
}) {
  const { label, direction } = delta(metric, value, previous);
  return (
    <span
      className="health-change"
      data-trend={direction > 0 ? "better" : direction < 0 ? "worse" : "neutral"}
    >
      {label}
    </span>
  );
}

export function TableButton({ table, onToggle }: { table: boolean; onToggle: () => void }) {
  return (
    <Button size="sm" onClick={onToggle} aria-label={table ? "View charts" : "View as table"}>
      {table ? <ChartLine size={14} /> : <Table2 size={14} />}
      {table ? "Charts" : "Table"}
    </Button>
  );
}

// The range control shares the plot bounds so its stops line up with the chart symbols.
const plotBounds = { left: 64, right: 25, top: 12, bottom: 34 };
/** A cent, in the unit of a cost: an axis keeps a height even when nothing was spent. */
const ONE_CENT = 10_000;

export function HealthTrends({
  runs,
  prior,
  days,
  end,
  metric,
  report,
  denied,
  median,
  previousMedian,
  inspect,
}: {
  runs: RunView[];
  prior: RunView[] | null;
  days: number;
  end: number;
  metric: Metric;
  report: Report;
  denied: Set<string>;
  median: number | null;
  previousMedian: number | null;
  inspect: (target: Inspection) => void;
}) {
  const { tokens } = useTheme();
  const [table, setTable] = useState(false);
  const [compare, setCompare] = useState(true);
  const [week, setWeek] = useState(false);
  const [offset, setOffset] = useState(0);
  const volume = report === "Volume";
  const weekly = volume && days > 7 && week;
  const size =
    metric === "median" ? days : volume ? (weekly ? 7 : 1) : days === 90 ? 6 : days === 30 ? 3 : 1;
  const current = useMemo(
    () => intervals(runs, end, days, size, metric, denied, median),
    [runs, end, days, size, metric, denied, median],
  );
  const previous = useMemo(
    () =>
      compare && prior
        ? intervals(prior, end - days * DAY_MS, days, size, metric, denied, previousMedian)
        : null,
    [compare, prior, end, days, size, metric, denied, previousMedian],
  );
  const last = current.length - 1;
  const index = last - Math.floor(offset / size);
  const item = current[index];
  const before = previous?.[index];
  const heading = (volume ? (weekly ? "Weekly " : "Daily ") : "") + metrics[metric][0];
  const choose = (i: number) => setOffset((last - i) * size);
  const option = useMemo<EChartsOption>(() => {
    const color = tokens.dataviz.series[0];
    const dim = tokens.ink.muted;
    const bar = metric === "median";
    const common = {
      type: bar ? ("bar" as const) : ("line" as const),
      barMaxWidth: 54,
      showAllSymbol: true,
      connectNulls: false,
    };
    const max = Math.max(
      0,
      ...current.map((d) => d.value ?? 0),
      ...(previous ?? []).map((d) => d.value ?? 0),
    );
    const isPercent = metric === "repeat" || metric === "rate";
    const ceiling = isPercent
      ? Math.max(10, Math.ceil(max / 10) * 10)
      : metric === "cost" || metric === "unit"
        ? Math.max(ONE_CENT, max)
        : Math.max(2, Math.ceil(max / 2) * 2);
    return {
      animation: false,
      grid: { ...plotBounds, outerBoundsMode: "none" },
      xAxis: {
        type: "category",
        boundaryGap: bar,
        data: current.map((d) => (bar ? d.date : dateLabel(d.start + DAY_MS))),
        axisTick: { show: false },
        axisLine: { show: false },
        axisLabel: {
          color: dim,
          margin: 14,
          hideOverlap: true,
          showMinLabel: true,
          showMaxLabel: true,
          interval: (i: number) => i === last || i % Math.max(1, Math.ceil(last / 4)) === 0,
        },
      },
      yAxis: {
        type: "value",
        max: ceiling,
        interval: ceiling / 2,
        splitLine: { lineStyle: { color: tokens.borders.subtle } },
        axisLabel: {
          color: dim,
          formatter: (v: number) => (isPercent ? `${v}%` : display(metric, v)),
        },
      },
      series: [
        ...(previous
          ? [
              {
                ...common,
                name: "Previous",
                data: previous.map((row) => row.value),
                symbolSize: 4,
                itemStyle: { color: dim },
                lineStyle: { type: "dashed" as const, color: dim, width: 1.6 },
              },
            ]
          : []),
        {
          ...common,
          name: "Current",
          data: current.map((row) => row.value),
          symbol: "circle",
          symbolSize: (_n: unknown, info: { dataIndex: number }) =>
            info.dataIndex === index ? 9 : last > 44 ? 4 : 6,
          itemStyle: { color, borderColor: tokens.surfaces.base, borderWidth: 1 },
          lineStyle: { width: 2.5, color },
        },
      ],
    };
  }, [tokens, metric, current, previous, index, last]);
  if (!item) return null;
  const open = (i: number) => {
    const bucket = current[i];
    if (!bucket) return;
    choose(i);
    inspect({ title: `Runs for ${bucket.date}`, runs: bucket.runs, metric });
  };
  const empty = !current.some((d) => d.value !== null) && !previous?.some((d) => d.value !== null);
  return (
    <section className="health-plot" aria-label={`${heading} trend`}>
      <div className="health-row">
        <h2>{heading}</h2>
        <div className="health-actions">
          {prior && (
            <button
              type="button"
              aria-pressed={compare}
              aria-label="Toggle previous period"
              onClick={() => setCompare(!compare)}
            >
              {compare ? <Eye size={14} /> : <EyeOff size={14} />}Previous period
            </button>
          )}
          <TableButton table={table} onToggle={() => setTable(!table)} />
        </div>
      </div>
      {volume && days > 7 ? (
        <div className="health-row">
          <fieldset aria-label="Interval" className="health-segment">
            {["Daily", "Weekly"].map((label, i) => (
              <button
                type="button"
                key={label}
                aria-pressed={weekly === Boolean(i)}
                onClick={() => setWeek(Boolean(i))}
              >
                {label}
              </button>
            ))}
          </fieldset>
          {weekly && days % 7 > 0 && <span>First interval covers {days % 7} days</span>}
        </div>
      ) : null}
      {metric === "median" && <p>Duration is available for the full project period only.</p>}
      {table ? (
        <div className="health-table">
          <table aria-label={heading}>
            <thead>
              <tr>
                <th scope="col">Date{previous && <small>Previous</small>}</th>
                <th scope="col">Value{previous && <small>Previous</small>}</th>
                {previous && <th scope="col">Change</th>}
              </tr>
            </thead>
            <tbody>
              {current.map((point, i) => {
                const base = previous?.[i];
                return (
                  <tr key={point.start} aria-current={i === index ? "date" : undefined}>
                    <th scope="row">
                      <button
                        type="button"
                        aria-label={`Runs for ${point.date}`}
                        onClick={() => open(i)}
                      >
                        {point.date}
                      </button>
                      {base && <small>{base.date}</small>}
                    </th>
                    <td>
                      {display(metric, point.value)}
                      {base && <small>{display(metric, base.value)}</small>}
                    </td>
                    {base && (
                      <td>
                        <Change metric={metric} value={point.value} previous={base.value} />
                      </td>
                    )}
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ) : (
        <>
          {empty ? (
            <p className="health-no-series" role="status">
              {metric === "unit"
                ? "No deliveries in this selection."
                : metric === "median"
                  ? "No duration available for this period."
                  : metric === "rate"
                    ? "No finished runs in this selection."
                    : "No observations for this metric."}
            </p>
          ) : (
            <div className="health-chart">
              <EChartsBox
                ariaLabel={`${heading} over ${days} days${previous ? " and the previous period" : ""}`}
                option={option}
              />
              {last > 0 && (
                <div className="health-slider" style={plotBounds}>
                  <div style={{ left: `${(100 * index) / last}%` }} />
                  <input
                    type="range"
                    min={0}
                    max={last}
                    value={index}
                    aria-label="Choose a date"
                    aria-valuetext={`${item.date} · ${display(metric, item.value)}`}
                    onChange={(e) => choose(e.currentTarget.valueAsNumber)}
                  />
                </div>
              )}
            </div>
          )}
          {volume && !weekly && days > 7 && (
            <div className="health-stepper">
              <Button
                disabled={index === 0}
                aria-label="Previous day"
                onClick={() => choose(index - 1)}
              >
                <ArrowLeft size={16} />
              </Button>
              <select
                aria-label="Go to day"
                value={index}
                onChange={(e) => choose(Number(e.target.value))}
              >
                {current.map((point, i) => (
                  <option key={point.start} value={i}>
                    {point.date}
                  </option>
                ))}
              </select>
              <Button
                disabled={index === last}
                aria-label="Next day"
                onClick={() => choose(index + 1)}
              >
                <ArrowRight size={16} />
              </Button>
            </div>
          )}
          <div className="health-readout" aria-live="polite">
            <span>
              <i />
              {item.date}
              <b>{display(metric, item.value)}</b>
            </span>
            {before && (
              <>
                <span>
                  <i className="prior" />
                  {before.date}
                  <b>{display(metric, before.value)}</b>
                </span>
                <Change metric={metric} value={item.value} previous={before.value} />
              </>
            )}
            <button type="button" onClick={() => open(index)}>
              Runs for {item.date} <ChevronRight size={14} />
            </button>
          </div>
        </>
      )}
    </section>
  );
}
