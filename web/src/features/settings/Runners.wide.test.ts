// @vitest-environment jsdom
// The cases of the runners in Settings on a wide screen, which `runnersOnScreen` runs.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { runRunnersOn } from "./runnersOnScreen";

runRunnersOn(1440);
