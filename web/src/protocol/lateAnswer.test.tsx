// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { yuntaClient } from "./client";
import type { RunView } from "./generated";
import { queryKeys, useRun } from "./queries";

it("keeps the later state of a run when an answer asked for before it arrives after it", async () => {
  const run = (revision: number, status: string) =>
    ({ id: "01JTESTRUN", revision, status, sessions: [], decisions: [] }) as unknown as RunView;
  let answer: (run: RunView) => void = () => {};
  vi.spyOn(yuntaClient, "call").mockReturnValue(
    new Promise((resolve) => {
      answer = resolve as typeof answer;
    }) as never,
  );
  const client = new QueryClient();
  const { result } = renderHook(() => useRun("01JTESTRUN"), {
    wrapper: ({ children }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    ),
  });
  await waitFor(() => expect(result.current.isFetching).toBe(true));
  act(() => {
    client.setQueryData(queryKeys.run("01JTESTRUN"), run(26, "finished"));
  });
  await act(async () => answer(run(25, "running")));
  await waitFor(() => expect(result.current.isFetching).toBe(false));
  expect(result.current.data).toMatchObject({ revision: 26, status: "finished" });
});
