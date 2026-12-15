# The $50 shipping bug

A customer reports that an order worth exactly $50 still costs $5 to ship. The store promises free shipping **from $50**. The existing test checks both sides of the boundary and the boundary itself.

## Start on the issue

On a connected GitHub issue with the report in its body, a team member comments `/yunta run yunta/fix`. The bridge supplies the issue title and body to the starter workflow. [See the handoff and trust checks](guides/bridges.md).

For a closer look at the engine, the example below uses a [smaller local workflow](guides/writing-workflows.md) with a fixed request. It ends at review so you can study both outcomes without pushing a branch.

## Compare the evidence

Both candidate patches come with the same message from the agent, “Done.” The project command runs outside the editing step.

| Order | Expected charge | First patch · `> 50` | Corrected patch · `>= 50` |
| --- | --- | --- | --- |
| $49 | $5 | $5 | $5 |
| **$50** | **$0** | **$5 · fails** | **$0 · passes** |
| $51 | $0 | $0 | $0 |

![The first patch blocks review while the second opens a human choice.](assets/flow.svg)

**First patch.** Yunta records the failed delivery judgment. The open decision offers `retry` and `stop`. If a client tries `accept`, the daemon returns `unknown_option`. The review step has no open decision to accept.

**Corrected patch.** The same check passes. Yunta starts `review`. The reviewer can accept the change or route it back to `fix` with a note. Each new change faces the check again.

## Read the trail

Open a run in **Work**, choose **Events** and look for `delivery_judged`. On failure, `decision_opened` records the failure choices. On success, `node_started` for `review` comes before its `decision_opened`. After acceptance, inspect the receipt.

```sh
yunta open <run-id>
yunta receipt <run-id>
yunta verify <run-id> --json
```

Verification checks the recorded receipt. It cannot tell you which cases your tests omit. If the suite only checks $49 and $51, both patches pass. Keep the $50 assertion in the project and [make the boundary rule available to the next agent](guides/learning.md).

[Build this example](guides/writing-workflows.md) · [Take a real change to a pull request](guides/configure.md#take-a-fix-to-a-pull-request)
