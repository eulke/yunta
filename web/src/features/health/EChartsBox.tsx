import { BarChart, LineChart } from "echarts/charts";
import { GridComponent } from "echarts/components";
import * as echarts from "echarts/core";
import { SVGRenderer } from "echarts/renderers";
import { useEffect, useRef } from "react";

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

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    // Skip ECharts init in zero-layout jsdom environments without SVG measurement support.
    if (typeof window === "undefined" || typeof SVGElement === "undefined") {
      return;
    }
    let chart: echarts.ECharts | null = null;
    try {
      chart = echarts.init(el, undefined, { renderer: "svg" });
      chartRef.current = chart;
    } catch {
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
  }, []);

  useEffect(() => {
    const chart = chartRef.current;
    if (!chart) return;
    chart.setOption(option, { notMerge: true, lazyUpdate: true });
  }, [option]);

  return <div ref={hostRef} role="img" aria-label={ariaLabel} className="h-full w-full" />;
}
