// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EChartsBox } from "./EChartsBox";

const { mockInit } = vi.hoisted(() => ({
  mockInit: vi.fn(),
}));

vi.mock("echarts/core", async (importOriginal) => {
  const actual = await importOriginal<typeof import("echarts/core")>();
  return {
    ...actual,
    init: mockInit,
  };
});

afterEach(() => {
  cleanup();
  mockInit.mockReset();
});

describe("EChartsBox", () => {
  it("renders a readable fallback with Retry when chart initialization fails and recovers on retry", () => {
    const dispose = vi.fn();
    const setOption = vi.fn();
    const resize = vi.fn();
    mockInit
      .mockImplementationOnce(() => {
        throw new Error("SVG renderer init failed");
      })
      .mockImplementationOnce(() => ({ dispose, setOption, resize }));

    render(
      <EChartsBox
        ariaLabel="Run volume chart"
        option={
          {
            xAxis: { type: "category", data: ["Mon"] },
            yAxis: { type: "value" },
            series: [],
          } as never
        }
      />,
    );

    expect(screen.getByText("Chart unavailable in this browser view.")).toBeTruthy();
    const retry = screen.getByRole("button", { name: /retry chart/i });
    fireEvent.click(retry);

    expect(mockInit).toHaveBeenCalledTimes(2);
    expect(setOption).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Chart unavailable in this browser view.")).toBeNull();
  });
});
