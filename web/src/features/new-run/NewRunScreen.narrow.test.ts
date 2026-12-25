// @vitest-environment jsdom
// The New run script on a narrow screen, which `newRunOnScreen` runs. Each width is a suite of its own
// so they run side by side.
//
// Reached by: `crates/testkit/data/new_run_script.json`, `crates/protocol/src/views.rs`.

import { NARROW, runScriptOn } from "./newRunOnScreen";

runScriptOn(NARROW);
