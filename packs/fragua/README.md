# Fragua Pack

`yunta/fragua` is Yunta's flagship engineering workflow with three depths (`quick`, `direct`, and `thorough`), tiered runners (`triage`, `builder`, `fixer`, `reviewer`, `reviewer-alt`), automatic forward reopening when scope grows, and clean delivery judgment over the `test` invariant.

## Choosing independent controls

Select `fragua-guided` explicitly to start with a read-only plan on every request. The existing `fragua` workflow and its gate answers stay available. Compare the two definitions with `yunta check` before selecting a different workflow for new runs. Returning to `fragua` leaves existing runs and project configuration intact. Each run keeps its frozen definition. Preflight rejects a gate or option that the selected workflow does not declare. Remove answers for `kind` and `depth` when selecting `fragua-guided`.

The starter supplies boolean inputs. `consult` asks for a plan decision, `proof` requests a separate spec and `second` adds another review. All three default to true. The workflow checks coordination when the plan contains more than three tasks, independently of consultation. A request with `proof` disabled still requires task criteria. The project test invariant and the final delivery decision remain in force. A local answer keeps work on the branch.
