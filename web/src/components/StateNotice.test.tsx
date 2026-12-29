// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError } from "../protocol/client";
import {
  ErrorBanner,
  ErrorBoundary,
  isChunkLoadError,
  tryChunkReloadRecovery,
} from "./StateNotice";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.sessionStorage.clear();
});

describe("ErrorBanner", () => {
  it("renders problem and optional fix without primary-display rule or error.data leak", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });

    const err = new YuntaRpcError({
      code: "conflict",
      rule: "workflow_save",
      problem: "The workflow changed on disk.",
      fix: "Reload the latest revision before saving.",
      fault_id: "flt_1234abcd",
      retry_after_ms: 1500,
      data: { secret_workspace: "private-finance", hidden_project: "secret-repo" },
    });

    const onRetry = vi.fn();
    const onDismiss = vi.fn();
    render(<ErrorBanner error={err} onRetry={onRetry} onDismiss={onDismiss} />);

    const alert = screen.getByRole("alert");
    expect(alert.textContent).toContain("The workflow changed on disk.");
    expect(alert.textContent).toContain("Reload the latest revision before saving.");
    expect(alert.textContent).not.toContain("workflow_save");
    expect(alert.textContent).not.toContain("private-finance");
    expect(alert.textContent).not.toContain("secret-repo");

    // Technical details start collapsed.
    const toggle = screen.getByRole("button", { name: /technical details/i });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");

    const panel = document.getElementById(toggle.getAttribute("aria-controls") ?? "");
    expect(panel?.textContent).toContain("code: conflict");
    expect(panel?.textContent).toContain("rule: workflow_save");
    expect(panel?.textContent).toContain("fault_id: flt_1234abcd");
    expect(panel?.textContent).toContain("retry_after_ms: 1500");
    expect(panel?.textContent).not.toContain("private-finance");
    expect(panel?.textContent).not.toContain("secret-repo");

    // Copy details writes allowlisted text only.
    fireEvent.click(screen.getByRole("button", { name: /copy details/i }));
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    expect(writeText).toHaveBeenCalledWith(
      "code: conflict\nrule: workflow_save\nfault_id: flt_1234abcd\nretry_after_ms: 1500",
    );

    fireEvent.click(screen.getByRole("button", { name: /retry/i }));
    expect(onRetry).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: /dismiss error/i }));
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it("supports passive status role when announce is false", () => {
    render(<ErrorBanner error={new Error("Offline.")} announce={false} />);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("status").textContent).toContain("Offline.");
  });
});

function ThrowingBomb({ state }: { state: { shouldThrow: boolean; chunk?: boolean } }) {
  if (state.shouldThrow) {
    throw new Error(
      state.chunk ? "Failed to fetch dynamically imported module /assets/work.js" : "Render crash",
    );
  }
  return <p>Recovered view</p>;
}

describe("ErrorBoundary and chunk reload recovery", () => {
  it("keeps the recovery screen available when the browser blocks session storage", () => {
    vi.spyOn(window, "sessionStorage", "get").mockImplementation(() => {
      throw new DOMException("Storage disabled", "SecurityError");
    });
    const reload = vi.fn();
    expect(tryChunkReloadRecovery(undefined, reload)).toBe(false);
    expect(reload).not.toHaveBeenCalled();
  });

  it("detects chunk load errors and loop-guards reload recovery via sessionStorage", () => {
    expect(isChunkLoadError(new Error("Failed to fetch dynamically imported module /x.js"))).toBe(
      true,
    );
    const chunkErr = new Error("Loading chunk 42 failed.");
    chunkErr.name = "ChunkLoadError";
    expect(isChunkLoadError(chunkErr)).toBe(true);
    expect(isChunkLoadError(new Error("TypeError: undefined"))).toBe(false);

    const reload = vi.fn();
    expect(
      tryChunkReloadRecovery(window.sessionStorage, reload, 10_000, "http://localhost/work"),
    ).toBe(true);
    expect(reload).toHaveBeenCalledTimes(1);

    // Immediate second attempt for the same URL is blocked by loop guard.
    expect(
      tryChunkReloadRecovery(window.sessionStorage, reload, 15_000, "http://localhost/work"),
    ).toBe(false);
    expect(reload).toHaveBeenCalledTimes(1);

    // After cooldown expires, reload is allowed again.
    expect(
      tryChunkReloadRecovery(window.sessionStorage, reload, 45_000, "http://localhost/work"),
    ).toBe(true);
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it("catches render errors, triggers chunk reload once, and recovers on Retry", () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const state = { shouldThrow: true, chunk: false };

    const reloadSpy = vi.fn(() => false);
    const { rerender } = render(
      <ErrorBoundary reloadOnChunkError={reloadSpy}>
        <ThrowingBomb state={state} />
      </ErrorBoundary>,
    );
    expect(screen.getByRole("heading", { name: "Something went wrong" })).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("Render crash");
    expect(reloadSpy).not.toHaveBeenCalled();

    state.shouldThrow = false;
    fireEvent.click(screen.getByRole("button", { name: /retry/i }));
    expect(screen.getByText("Recovered view")).toBeTruthy();

    // Chunk error when loop guard refuses further reload shows chunk-specific fallback UI.
    state.shouldThrow = true;
    state.chunk = true;
    rerender(
      <ErrorBoundary reloadOnChunkError={reloadSpy}>
        <ThrowingBomb state={state} />
      </ErrorBoundary>,
    );
    expect(reloadSpy).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("heading", { name: "This view needs a page reload" })).toBeTruthy();
    expect(screen.getByRole("button", { name: /reload page/i })).toBeTruthy();
  });
});
