// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ThemeProvider } from "../../lib/theme";
import { yuntaClient } from "../../protocol/client";
import type { DaemonStatusView, InitializeResult, PackSummary } from "../../protocol/generated";
import { PROTOCOL_VERSION } from "../../protocol/generated";
import { PacksPage } from "./PacksPage";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const ADMIN_INIT: InitializeResult = {
  protocol_version: PROTOCOL_VERSION,
  server_version: "0.1.0",
  capabilities: ["web"],
  role: "admin",
  actor_id: "alice",
};

const READY_STATUS: DaemonStatusView = {
  version: "0.1.0",
  uptime_secs: 15,
  sandbox_backend: "seatbelt",
  live_runs: 0,
  waiting_runs: 0,
  socket_path: "/tmp/yunta.sock",
};

const SAMPLE_PACK: PackSummary = {
  name: "fragua",
  version: "1.0.0",
  publisher: "yunta",
  source: "/local/packs/fragua",
  manifest: {
    name: "fragua",
    version: "1.0.0",
    publisher: "yunta",
    description: "Feature delivery pack",
    license: "MIT",
  },
} as unknown as PackSummary;

describe("PacksPage", () => {
  it("uses local pack path labels, attributes scope-wide audit to scope, and invalidates workflows on pack add", async () => {
    vi.spyOn(yuntaClient, "initialize").mockResolvedValue(ADMIN_INIT);
    const callSpy = vi.spyOn(yuntaClient, "call").mockImplementation(async (method, params) => {
      if (method === "daemon.status") return READY_STATUS as never;
      if (method === "pack.list") {
        const p = params as { global?: boolean };
        return { items: p.global ? [] : [SAMPLE_PACK] } as never;
      }
      if (method === "pack.audit") {
        return { ok: true, detail: "all project packs verified" } as never;
      }
      if (method === "pack.add") {
        return { ok: true } as never;
      }
      return {} as never;
    });

    const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateSpy = vi.spyOn(qc, "invalidateQueries");

    render(
      <ThemeProvider>
        <QueryClientProvider client={qc}>
          <PacksPage />
        </QueryClientProvider>
      </ThemeProvider>,
    );

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /audit project packs/i })).toBeTruthy();
    });

    // Audit reports scope-level attribution rather than misattributing to a single pack card.
    fireEvent.click(screen.getByRole("button", { name: /audit project packs/i }));
    await waitFor(() => {
      expect(screen.getByText(/audit \(project scope\):/i)).toBeTruthy();
    });
    expect(callSpy).toHaveBeenCalledWith("pack.audit", { global: false });

    // Add pack modal labels local directory path (never repository URL) and invalidates workflows.
    fireEvent.click(screen.getByRole("button", { name: /add pack/i }));
    await waitFor(() => {
      expect(screen.getByLabelText("Local pack path")).toBeTruthy();
    });
    expect(screen.queryByText(/repository url/i)).toBeNull();

    fireEvent.change(screen.getByLabelText("Local pack path"), {
      target: { value: "packs/bugfix" },
    });
    fireEvent.click(screen.getByRole("button", { name: /install pack/i }));

    await waitFor(() => {
      expect(callSpy).toHaveBeenCalledWith("pack.add", {
        source: "packs/bugfix",
        global: false,
        yes: true,
      });
    });

    const invalidated = invalidateSpy.mock.calls.map((c) => JSON.stringify(c[0]?.queryKey));
    expect(invalidated).toContain(JSON.stringify(["workflows"]));
    expect(invalidated).toContain(JSON.stringify(["packs"]));
  });
});
