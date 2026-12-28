# Multi-phase walkthrough: capping webhook retry backoff

A customer reports GitHub issue `#42`: webhook delivery retries grow exponentially without bound and stall past attempt 10. The fix must cap `retry_delay_ms` at **30 seconds (`30000 ms`)** while keeping early delays (`1s`, `2s`, `4s`, `8s`) intact and avoiding integer overflow on large attempt counts.

This walkthrough traces how a multi-phase Yunta workflow isolates planning, scoped edits, independent verification, and human review.

## 1. Start the run with clear phase boundaries

On a connected repository, a teammate comments `/yunta run yunta/fix` on issue `#42` (see [bridges](guides/bridges.md)), or launches a local workflow directly:

```sh
yunta run backoff --json
```

In the [local `backoff` workflow](guides/writing-workflows.md), each phase has an explicit job and permission boundary:

| Phase | Kind | Boundary | Responsibility |
| --- | --- | --- | --- |
| `plan` | `agent` | `permissions: read`, `network: none` | Inspect `src/` and identify the uncapped exponential shift |
| `fix` | `agent` | `permissions: edit`, `scope: ["src/**"]` | Implement the 30-second cap; a change to `tests/**` does not pass |
| `retry-tests` | `command` | `invariant: true` | Run `tests/retry.sh` outside the editing agent against the candidate diff |
| `review` | `gate` | `ask: always`, `shows: [changes]` | Open human review only after `retry-tests` passes |

## 2. Compare three candidate outcomes

The editing agent returns “Done” in all three scenarios below. The invariant command runs outside the agent's session against attempts `0`, `3`, `5`, and `10`:

| Attempt | Expected delay | Uncapped shift (`1000 << n`) | Weakened test attempt | Bounded cap (`min(..., 30000)`) |
| --- | --- | --- | --- | --- |
| `0` | `1000 ms` | `1000 ms` | Write to `tests/retry.sh` refused | `1000 ms` |
| `3` | `8000 ms` | `8000 ms` | — | `8000 ms` |
| `5` | `30000 ms` | `32000 ms` (fails) | — | `30000 ms` (passes) |
| `10` | `30000 ms` | `1024000 ms` (fails) | — | `30000 ms` (passes) |

![Yunta lets only the changes of fix to src/** pass, evaluates tests outside the agent, and opens review only on pass while routing failure to recovery.](assets/flow.svg)

- **Uncapped shift:** `retry-tests` fails at attempt `5` and `10`. Yunta records a failed `delivery_judged` event and opens the failure recovery gate (`retry` or `stop`). Attempting `yunta decide <run-id> accept` returns `unknown_option` because `review` never opens.
- **Weakened test attempt:** `tests/**` lies outside `scope: ["src/**"]`. If the agent edits `tests/retry.sh` to relax the `30000 ms` assertion, the policy broker refuses the write. If a command of the agent changes the file, the step does not pass until the change is reverted. [Who holds what a step may write](explanation/security-and-sessions.md#who-holds-what-a-step-may-write)
- **Bounded 30-second cap:** `retry-tests` passes on every boundary case. The run asks for `review`. A reviewer reads the diff, leaves notes on its lines if needed, and chooses `accept` or `revise` (which routes back to `fix`, up to `max: 2`).

## 3. Inspect the event trail and verify the receipt

Open the run in **Runs** and choose **Record**, then **Events**. You can also inspect it from the CLI:

```sh
yunta open <run-id>
yunta receipt <run-id>
yunta verify <run-id> --json
```

Look for these event milestones in order:

1. `node_started` for `plan`, then `fix`.
2. `delivery_judged` recording the invariant result for `retry-tests`.
3. On failure: `decision_opened` for recovery (`retry` / `stop`). On pass: `node_started` for `review`, followed by its `decision_opened`.
4. After acceptance: `receipt` digest verified by `yunta verify <run-id> --json` (`"ok": true`).

> [!NOTE]
> Receipt verification proves the recorded check ran and passed against the accepted commit. It cannot catch edge cases your test suite omits—keep overflow and boundary cases (`attempt = 5`, `attempt = 10`) in your protected suite and [capture recurring lessons](guides/learning.md).

[Build and run this workflow locally](guides/writing-workflows.md) · [Take a real fix to a pull request](guides/configure.md#take-a-fix-to-a-pull-request)
