// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { YuntaRpcError, yuntaClient } from "../../protocol/client";
import type { AccountLink, KnownBridge } from "../../protocol/generated";
import { LinkedAccounts } from "./LinkedAccounts";

const TRACKER: KnownBridge = {
  name: "tracker",
  title: "Acme Tracker",
  version: "2.0.0",
  account: { title: "Tracker login", example: "octo-cat", hint: "As in the address of a profile." },
};
/** One that says nothing of accounts, so none can be linked in it. */
const PAGER: KnownBridge = { name: "pager", title: "Pager", version: "1.0.0" };

let sent: [method: string, params: unknown][] = [];

beforeEach(() => {
  sent = [];
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function open(bridges: readonly KnownBridge[], links: AccountLink[] = []) {
  vi.spyOn(yuntaClient, "call").mockImplementation((async (method: string, params: unknown) => {
    sent.push([method, params]);
    const { bridge, account } = (params ?? {}) as Partial<AccountLink>;
    const at = links.findIndex((link) => link.bridge === bridge && link.account === account);
    switch (method) {
      case "bridge.list":
        return { items: bridges };
      case "identity.list":
        return { items: [...links] };
      case "identity.link": {
        const link = params as AccountLink;
        const held = links[at];
        if (held && held.subject !== link.subject) {
          throw new YuntaRpcError({
            code: "conflict",
            rule: "account_linked",
            problem: `${account} of ${bridge} is linked to ${held.subject}.`,
            fix: "Unlink it first.",
          });
        }
        links.push(link);
        return link;
      }
      case "identity.unlink":
        links.splice(at, 1);
        return { ok: true };
      default:
        throw new Error(`Unexpected method ${method}`);
    }
  }) as typeof yuntaClient.call);
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <LinkedAccounts />
    </QueryClientProvider>,
  );
}

const section = async () => within(await screen.findByRole("region", { name: "Linked accounts" }));
const sentTo = (method: string) => sent.filter(([to]) => to === method).map(([, params]) => params);

describe("linked accounts", () => {
  it("links an account with the words of its bridge", async () => {
    open([PAGER, TRACKER]);
    fireEvent.click((await section()).getByRole("button", { name: "Link account" }));
    const dialog = within(screen.getByRole("dialog", { name: "Link account" }));
    expect(dialog.getAllByRole("option").map((option) => option.textContent)).toEqual([
      "Acme Tracker",
      "Another connector…",
    ]);
    const account = dialog.getByLabelText<HTMLInputElement>("Tracker login");
    expect(account.placeholder).toBe("octo-cat");
    expect(dialog.getByText("As in the address of a profile.")).toBeTruthy();
    const submit = dialog.getByRole<HTMLButtonElement>("button", { name: "Link account" });
    fireEvent.change(account, { target: { value: "sam-dev" } });
    for (const several of ["team:payments", "group:finance", "bridge:tracker"]) {
      fireEvent.change(dialog.getByLabelText("Person"), { target: { value: several } });
      expect(dialog.getByRole("alert")).toBeTruthy();
      expect(submit.disabled).toBe(true);
    }
    fireEvent.change(dialog.getByLabelText("Person"), { target: { value: "sam" } });
    fireEvent.click(submit);

    expect(await (await section()).findByText("sam-dev")).toBeTruthy();
    expect((await section()).getByText("Acme Tracker")).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(sentTo("identity.link")).toEqual([
      { bridge: "tracker", account: "sam-dev", subject: "sam" },
    ]);
  });

  it("says what to do when the account is somebody else's, and keeps what was written", async () => {
    open([TRACKER], [{ bridge: "tracker", account: "octo-cat", subject: "alice" }]);
    fireEvent.click((await section()).getByRole("button", { name: "Link account" }));
    const dialog = within(screen.getByRole("dialog", { name: "Link account" }));
    fireEvent.change(dialog.getByLabelText("Tracker login"), { target: { value: "octo-cat" } });
    fireEvent.change(dialog.getByLabelText("Person"), { target: { value: "sam" } });
    fireEvent.click(dialog.getByRole("button", { name: "Link account" }));
    const alert = await dialog.findByRole("alert");
    expect(alert.textContent).toContain("linked to alice.");
    expect(alert.textContent).toContain("Unlink it first.");
    expect(dialog.getByLabelText<HTMLInputElement>("Person").value).toBe("sam");
  });

  it("unlinks one of a bridge the server knows nothing of", async () => {
    open([TRACKER], [{ bridge: "chat", account: "T1/U5", subject: "alice" }]);
    const accounts = await section();
    expect(accounts.getByText("chat")).toBeTruthy();
    fireEvent.click(accounts.getByRole("button", { name: "Unlink T1/U5" }));
    const confirm = await screen.findByRole<HTMLButtonElement>("button", {
      name: "Unlink account",
    });
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fireEvent.click(confirm);
    await waitFor(() => expect(accounts.queryByText("T1/U5")).toBeNull());
    expect(sentTo("identity.unlink")).toEqual([{ bridge: "chat", account: "T1/U5" }]);
  });

  it("can link an account before its connector is installed", async () => {
    open([]);
    const accounts = await section();
    expect(accounts.getByText("No accounts are linked yet.")).toBeTruthy();
    fireEvent.click(accounts.getByRole("button", { name: "Link account" }));
    const dialog = within(screen.getByRole("dialog", { name: "Link account" }));
    const write = (label: string, value: string) =>
      fireEvent.change(dialog.getByLabelText(label), { target: { value } });
    write("Name of the connector", "tracker");
    write("Account", "octo-cat");
    write("Person", "alice");
    fireEvent.click(dialog.getByRole("button", { name: "Link account" }));
    expect(await accounts.findByText("octo-cat")).toBeTruthy();
    expect(sentTo("identity.link")).toEqual([
      { bridge: "tracker", account: "octo-cat", subject: "alice" },
    ]);
  });
});
