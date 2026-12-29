// @vitest-environment jsdom
// What the receipt of a run says of itself while it is read and verified. Only a verification that
// answered may say that it holds, or that it does not.
//
// Reached by: `web/src/protocol/queries.tsx`.

import { act, cleanup, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  type Asked,
  Layout,
  offScreen,
  onScreen,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "../runWindowApp";

const RECEIPT = { through: 10, log_digest: "sha256:abcdef", created_at: 100 };

let daemon: RunDaemon;

beforeEach(async () => {
  onScreen();
  new Layout();
  daemon = new RunDaemon("delivered");
  renderRunApp(daemon, `${RUN_ADDRESS}?record=receipt`);
  await settle();
});
afterEach(() => {
  cleanup();
  offScreen();
});

/** The daemon does `what` with the request of `method` that waits. */
async function does(method: string, what: (asked: Asked) => void) {
  await act(async () => what(daemon.next((asked) => asked.method === method)));
  await settle();
}
const verdict = () => screen.getByRole("heading", { name: /receipt/i }).textContent;

it("says that it verifies until the daemon answers, and then what it found", async () => {
  await does("run.receipt", (asked) => asked.answer(RECEIPT));
  expect(verdict()).toBe("Verifying the receipt…");
  await does("run.verify", (asked) => asked.answer({ ok: false, reasons: ["Log mismatch"] }));
  expect(verdict()).toBe("The receipt does not verify");
  expect(screen.getByText("Log mismatch")).toBeTruthy();

  const user = userEvent.setup({ delay: null });
  await user.click(screen.getByRole("button", { name: "Verify again" }));
  await settle();
  expect(verdict()).toBe("Verifying the receipt…");
  await does("run.verify", (asked) => asked.refuse({ code: "unavailable", problem: "Try later." }));
  expect(verdict()).toBe("Could not verify the receipt");
  expect(screen.getByText("Try later.")).toBeTruthy();

  await user.click(screen.getByRole("button", { name: "Verify again" }));
  await settle();
  expect(verdict()).toBe("Verifying the receipt…");
  await does("run.verify", (asked) => asked.answer({ ok: true, reasons: [] }));
  expect(verdict()).toBe("Verified receipt");
});

it("says each figure of who answered once, with why another model came in", async () => {
  const session = { node: "build", provider: "claude", cli: "claude", model: "claude-opus-5-6" };
  const opus = { ...session, model_name: "Opus 5.6" };
  const flagged = { model_name: "Opus 4.8", from: "Opus 5.6", because: "flagged" };
  await does("run.receipt", (asked) =>
    asked.answer({
      ...RECEIPT,
      sessions: [
        { ...opus, id: "a", task: "cap", stand_in: flagged },
        { ...opus, id: "b", task: "docs", stand_in: flagged },
        { ...opus, id: "c", task: "overflow" },
      ],
    }),
  );
  const models = screen.getByRole("heading", { name: "Models" }).nextElementSibling;
  const said = [...(models?.children ?? [])].map(({ textContent }) => textContent);
  expect(said).toEqual(["Opus 5.6 then Opus 4.8 flagged request", "Opus 5.6"]);
  expect(models?.querySelectorAll(".provider-mark")).toHaveLength(2);
});

it("does not call it unverified while nobody could ask", async () => {
  await act(async () => window.dispatchEvent(new Event("offline")));
  await does("run.receipt", (asked) => asked.answer(RECEIPT));
  expect(verdict()).toBe("Verifying the receipt…");
});

it("says that a receipt could not be read, or that there is none yet", async () => {
  await does("run.receipt", (asked) =>
    asked.refuse({ code: "unavailable", problem: "Disk is full." }),
  );
  expect(screen.getByText("Disk is full.")).toBeTruthy();
  expect(screen.queryByText("No receipt yet")).toBeNull();
});

it.each([
  ["refuses", () => vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(new Error("No"))],
  // A page that is neither on https nor on this machine.
  [
    "is not there",
    () => vi.spyOn(navigator, "clipboard", "get").mockReturnValue(undefined as never),
  ],
])("gives the digest to copy by hand when the clipboard %s", async (_, breaks) => {
  await does("run.receipt", (asked) => asked.answer(RECEIPT));
  const user = userEvent.setup({ delay: null });
  breaks();
  await user.click(screen.getByRole("button", { name: "Copy digest" }));
  await settle();
  expect(screen.getByLabelText<HTMLTextAreaElement>(/by hand|manually/i).value).toBe(
    RECEIPT.log_digest,
  );
});
