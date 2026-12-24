// @vitest-environment jsdom
// The New run script on a wide screen, which `newRunOnScreen` runs. Each width is a suite of its own
// so they run side by side.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { runScriptOn, WIDE } from "./newRunOnScreen";

runScriptOn(WIDE);
