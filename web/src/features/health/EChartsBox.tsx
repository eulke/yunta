import { BarChart, LineChart } from "echarts/charts";
import { GridComponent } from "echarts/components";
import * as echarts from "echarts/core";
import { SVGRenderer } from "echarts/renderers";
import { AlertTriangle, RefreshCw } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Button } from "../../components/ui";

echarts.use([BarChart, LineChart, GridComponent, SVGRenderer]);

export type EChartsOption = echarts.ComposeOption<
  | import("echarts/charts").BarSeriesOption
  | import("echarts/charts").LineSeriesOption
  | import("echarts/components").GridComponentOption
>;

export interface EChartsBoxProps {
  option: EChartsOption;
  ariaLabel: string;
}

/**
 * Tree-shaken SVG-rendered ECharts host sized with ResizeObserver and cleanly
 * disposed on unmount. Uses only Surco theme tokens passed via `option`.
 */
export function EChartsBox({ option, ariaLabel }: EChartsBoxProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const chartRef = useRef<echarts.ECharts | null>(null);
  const [chartFailed, setChartFailed] = useState(false);

  useEffect(() => {
    const el = hostRef.current;
    if (!el || chartFailed) return;
    // Skip ECharts init in zero-layout jsdom environments without SVG measurement support.
    if (typeof window === "undefined" || typeof SVGElement === "undefined") {
      return;
    }
    let chart: echarts.ECharts | null = null;
    try {
      chart = echarts.init(el, undefined, { renderer: "svg" });
      chartRef.current = chart;
    } catch {
      chartRef.current = null;
      setChartFailed(true);
      return;
    }

    const observer =
      typeof ResizeObserver !== "undefined"
        ? new ResizeObserver(() => {
            chart?.resize();
          })
        : null;
    observer?.observe(el);

    return () => {
      observer?.disconnect();
      chart?.dispose();
      chartRef.current = null;
    };
  }, [chartFailed]);

  useEffect(() => {
    const chart = chartRef.current;
    if (!chart || chartFailed) return;
    try {
      chart.setOption(option, { notMerge: true, lazyUpdate: true });
    } catch {
      chart.dispose();
      chartRef.current = null;
      setChartFailed(true);
    }
  }, [option, chartFailed]);

  if (chartFailed) {
    return (
      <div
        role="img"
        aria-label={ariaLabel}
        className="flex h-full w-full flex-col items-center justify-center gap-2 rounded-sm border border-border-subtle bg-surface-subtle px-4 py-6 text-center"
      >
        <div role="status" className="flex items-center gap-2 text-label text-ink-muted">
          <AlertTriangle className="h-4 w-4 text-tone-warning-fg shrink-0" aria-hidden />
          <span>Chart unavailable in this browser view.</span>
        </div>
        <Button
          variant="secondary"
          size="sm"
          onClick={() => {
            setChartFailed(false);
          }}
        >
          <RefreshCw className="h-3.5 w-3.5" aria-hidden />
          Retry chart
        </Button>
      </div>
    );
  }

  return <div ref={hostRef} role="img" aria-label={ariaLabel} className="h-full w-full" />;
}
