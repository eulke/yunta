// @vitest-environment jsdom
// The reader of the code a run shows: its module comes over the network, and may not come.

import { renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import * as module from "../wasm/yunta_domain_wasm.js";
import { fetchCodeReader, useCodeReader } from "./codeReader";
import { codeReaderFromDisk } from "./codeReaderFromDisk";

const PROOF = "fn world() -> World {\n    let one = 1;\n    World { one }\n}\n";
const PATCH = "@@ -1 +1 @@\n-one\n+two";
const load = vi.hoisted(() => vi.fn());
vi.mock("./domainWasm", () => ({ loadDomainWasmModule: load }));

it("leaves code whole while its module cannot arrive, and folds the first one opened after it did", async () => {
  load.mockRejectedValue(new Error("offline"));
  const { result: offline } = renderHook(useCodeReader);
  expect(offline.current).toBeNull();
  await waitFor(() => expect(offline.current).not.toBeNull());
  expect(offline.current?.foldsOfProof("tests/world.rs", PROOF, [])).toEqual([]);
  expect(offline.current?.plannedLines(PATCH).map(({ text }) => text)).toEqual(PATCH.split("\n"));

  codeReaderFromDisk();
  load.mockResolvedValue(module);
  await fetchCodeReader();
  const { result: opened } = renderHook(useCodeReader);
  expect(opened.current?.foldsOfProof("tests/world.rs", PROOF, [])).toEqual([
    { first: 1, last: 4, says: "fn world() -> World · 4 lines" },
  ]);
});
