// @vitest-environment jsdom
// The cases of a stopped run on a narrow screen, which `continueWithOnScreen` runs.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { runStoppedRunsOn } from "./continueWithOnScreen";

runStoppedRunsOn(390);
