// @vitest-environment jsdom
// The cases of the profiles in Settings on a narrow screen, which `profilesOnScreen` runs.
//
// Reached by: `crates/testkit/data/model_picker_script.json`, `crates/protocol/src/views.rs`.

import { runAgentProfilesOn } from "./profilesOnScreen";

runAgentProfilesOn(390);
