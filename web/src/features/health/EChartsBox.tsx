import { BarChart, LineChart, ScatterChart } from "echarts/charts";
import { GridComponent, LegendComponent, TooltipComponent } from "echarts/components";
import * as echarts from "echarts/core";
import { SVGRenderer } from "echarts/renderers";
import { useEffect, useRef } from "react";

echarts.use([
  BarChart,
  LineChart,
  ScatterChart,
  GridComponent,
  LegendComponent,
  TooltipComponent,
  SVGRenderer,
]);

export type EChartsOption = echarts.ComposeOption<
  | import("echarts/charts").BarSeriesOption
  | import("echarts/charts").LineSeriesOption
  | import("echarts/charts").ScatterSeriesOption
  | import("echarts/components").GridComponentOption
  | import("echarts/components").LegendComponentOption
  | import("echarts/components").TooltipComponentOption
>;

export interface EChartsBoxProps {
  option: EChartsOption;
  height?: number;
  ariaLabel: string;
  onPointClick?: (params: { name: string; seriesName: string; dataIndex: number }) => void;
}

/**
 * Tree-shaken SVG-rendered ECharts host sized with ResizeObserver and cleanly
 * disposed on unmount. Uses only Surco theme tokens passed via `option`.
 */
export function EChartsBox({ option, height = 220, ariaLabel, onPointClick }: EChartsBoxProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const chartRef = useRef<echarts.ECharts | null>(null);
  const clickHandlerRef = useRef(onPointClick);
  clickHandlerRef.current = onPointClick;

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
      chart.on("click", (params) => {
        clickHandlerRef.current?.({
          name: typeof params.name === "string" ? params.name : "",
          seriesName: typeof params.seriesName === "string" ? params.seriesName : "",
          dataIndex: typeof params.dataIndex === "number" ? params.dataIndex : 0,
        });
      });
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

  return (
    <div
      ref={hostRef}
      role="img"
      aria-label={ariaLabel}
      style={{ height: `${height}px` }}
      className={`w-full ${onPointClick ? "cursor-pointer" : ""}`}
    />
  );
}
