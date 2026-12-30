# Write and test a workflow

## Build a workflow from an example

`yunta init` installs the official `workflow-builder` pack. In an existing project, add it with `yunta pack add workflow-builder`. Connect a [provider for the `builder` role](configure.md#connect-a-provider-and-a-real-test). The builder reads your project and keeps its draft in the run.

### In the app

1. Open **Workflows → New workflow**. Describe a task you repeat, such as “When I add a command, check that it has a usage example and report what's missing.” Choose **Start guided run**.
2. Answer the builder's questions about what to check, when to stop and where you want a say. You can leave and reopen the run.
3. Review the **Map**, **Steps** and **YAML**. On a narrow screen, choose **View draft** and switch back with **Conversation**. Where available, **Try a case** lets you walk through choices and failure paths without running commands.
4. To revise the draft, write a note such as “Include the file and line for each example” and choose **Request changes**. If a check fails, choose **Request a fix** with the note field empty. Yunta prepares a note with the first error. Review it before sending or go back to edit it.
5. Choose **Accept the draft**, enter an unused workflow name and choose **Approve & save**. To keep the draft in the receipt and save later, choose **Accept only**. Return to the finished run to save it.

To start with a real example, choose **Build from a run** in **New workflow** or **Build from this run** on a finished run. Review the summary before you send it. It includes the run and workflow IDs, visited steps and selected options. It omits messages, notes and file contents. Open **Compare with** in the preview to see that path alongside the draft.

Yunta verifies the receipt and checks the accepted YAML against the project before saving. Saving never starts a run. On a local server, choose **Use this workflow** to prepare a run or **Open in Studio** to edit the file. On a remote server, saving opens a draft pull request.

To design the steps yourself, choose **Start from scratch** in **New workflow**.

### In the terminal

```sh
yunta run yunta/workflow-builder "When I add a command, check that it has a usage example and report what's missing."
```

Open the run with `yunta open <run-id>` and answer the questions. Read the proposed steps, permissions and YAML with `yunta read <run-id> --step draft`.

After you accept the draft, choose an unused name and save it with the ID of the completed run.

```sh
yunta new check-examples --from-run <run-id>
```

Yunta verifies the receipt and checks the YAML before writing `.yunta/workflows/check-examples.yaml`. Saving never runs the workflow. Inspect its inputs with `yunta show check-examples` before you try it.

## Write a workflow by hand

Build a multi-phase workflow that investigates a webhook retry bug in read-only mode, restricts code edits to `src/**`, runs a protected test invariant outside the agent, and opens human review only when every boundary case passes. This exercise runs locally without pushing a pull request.

## 1. Give the engine a test it can trust

Start in a disposable Git repository configured with [a provider and the retry test command](configure.md#connect-a-provider-and-a-real-test). Create `src/` and `tests/`, then save the uncapped starting implementation as `src/retry.sh`:

```sh file=src/retry.sh
attempt="$1"
delay=1000
i=0
while [ "$i" -lt "$attempt" ]; do
  delay=$((delay * 2))
  i=$((i + 1))
done
echo "$delay"
```

Save the boundary test suite as `tests/retry.sh`. It checks early exponential steps (`0` and `3`) and verifies that attempts `5` and `10` cap cleanly at `30000 ms`:

```sh file=tests/retry.sh
set -eu
test "$(sh src/retry.sh 0)" = 1000
test "$(sh src/retry.sh 3)" = 8000
test "$(sh src/retry.sh 5)" = 30000
test "$(sh src/retry.sh 10)" = 30000
```

Run `sh tests/retry.sh`. It exits non-zero at attempt `5` (`32000` instead of `30000`). Commit both files to your base branch so the workflow begins from a verified failing baseline.

## 2. Define the multi-phase workflow

Save `.yunta/workflows/backoff.yaml` (team workflows live under `.yunta/workflows/`; personal workflows live under `~/.yunta/workflows/`). Click any node card above the YAML to trace its block:

```yaml workflow=backoff
version: 1
description: Cap webhook retry backoff at 30 seconds before review.
defaults:
  role: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    permissions: read
    network: none
    outputs: { summary: text }
    prompt: Inspect src/retry.sh and identify why large retry attempts exceed 30000 ms.
  fix:
    kind: agent
    after: [plan]
    permissions: edit
    scope: ["src/**"]
    context: [nodes.plan.summary]
    prompt: Cap the retry delay in src/retry.sh at 30000 ms while preserving early attempts.
  retry-tests:
    kind: command
    run: test
    invariant: true
  review:
    kind: gate
    after: [fix]
    ask: always
    shows: [changes]
    message: Accept the retry backoff cap?
    options:
      - { id: accept, label: Accept change }
      - { id: revise, label: Revise change, to: fix, max: 2 }
```

Both `plan` and `fix` inherit `defaults.role: builder`. Set `role` on a step to override the default. A read-only agent can ask for several reviewers with `roles: [reviewer, reviewer-alt]`.

To share a tested model with the workflow, put it under [`defaults.roles.builder`](../reference/language.md#workflow-roles-and-agent-profiles). A project can assign `builder` to its own agent profile. The person who starts a run can [pick another model](cli.md#choose-the-models-of-one-run) for that run alone.

## 3. Understand how each node executes

![Yunta lets only the changes of fix to src/** pass, evaluates tests outside the agent, and opens review only on pass while routing failure to recovery.](../assets/flow.svg)

1. **`plan`** runs read-only with `network: none`. It inspects the code without modifying the worktree.
2. **`fix`** waits for `plan` (`after: [plan]`), and only its changes to `src/**` pass. The OS sandbox keeps `.yunta/` read-only. To close `tests/` in the same way, [name it in `judges`](../explanation/security-and-sessions.md#who-holds-what-a-step-may-write).
3. **`retry-tests`** invokes the project's configured `test` command (`sh tests/retry.sh`) outside the agent's session before any gate that shows changes.
4. **`review`** opens only when `retry-tests` passes. Choosing `revise` routes back to `fix` (at most twice), and every revised commit faces `retry-tests` again.

> [!WARNING]
> Keep `invariant: true` commands independent. Adding `after: [fix]` to an invariant fails `yunta check` because the engine schedules invariants automatically across delivery checkpoints rather than at one fixed graph edge.

## 4. Check, graph, and run

```sh
yunta check backoff
yunta show backoff
yunta graph backoff --format mermaid
yunta run backoff --json
```

When the run pauses at `review`, inspect available choices and either accept or send back a concrete revision note:

```sh
yunta decide <run-id> --json
yunta decide <run-id> revise --text "Keep attempt 0 at 1000 ms and guard overflow on attempt 64."
```

After acceptance, confirm the recorded receipt with `yunta verify <run-id> --json` or [compare the event trails](../example.md#3-inspect-the-event-trail-and-verify-the-receipt).

## 5. Next steps for custom workflows

- **Scaffold multi-task flows:** run `yunta new feature --shape tasks` and `yunta check feature` to generate a plan → approve → implement skeleton, or inspect [the starter fix](../../packs/starter/workflows/fix.yaml) for adding a `pull_request` node.
- **Leave the plan to its guide:** an agent with a `tasks` output receives how to write a plan that somebody who does not know the code can read, its drawing included. In the prompt, say only what your team adds, such as the figures to compare.
- **Pass structured data between steps:** declare `reads` on a command node to receive upstream context at `$YUNTA_CONTEXT`, and write declared outputs to `$YUNTA_OUTPUTS` (validated atomically on exit).
- **Automate bounded recovery:** start with `on_failure: { "*": ask }` while developing, then add bounded retries (`{ retry: 1 }`) or standby repair routes as shown in [Fragua](../gallery.md#explore-fraguas-three-depths).
- **Edit visually without losing comments:** open the workflow in [Studio](web.md#edit-a-workflow-in-studio) to modify nodes and YAML together with compare-and-swap save protection.

[Workflow language reference](../reference/language.md) · [Package your workflow as a pack](writing-packs.md)
