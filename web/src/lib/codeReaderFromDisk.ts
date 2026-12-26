// The reader of code of the suites: the module `cargo xtask web --domain-wasm` leaves in
// `src/wasm`, read from the disk, since jsdom fetches nothing.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as module from "../wasm/yunta_domain_wasm.js";
import { type CodeReader, readerOf } from "./codeReader";

export function codeReaderFromDisk(): CodeReader {
  const here = dirname(fileURLToPath(import.meta.url));
  module.initSync({ module: readFileSync(join(here, "../wasm/yunta_domain_wasm_bg.wasm")) });
  return readerOf(module);
}
