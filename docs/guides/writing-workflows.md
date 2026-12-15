# Build a workflow with a delivery check

Give a coding agent permission to change shipping logic, keep the tests outside its write scope and put a person in charge of the final decision. This exercise ends locally. It has no pull request step.

## Give the engine a test it can trust

Use a disposable Git repository with [the shipping configuration](configure.md#connect-a-provider-and-a-real-test) and an authenticated provider. Create `src` and `tests`. Save this starting implementation as `src/shipping.sh`.

```sh file=src/shipping.sh
if [ "$1" -gt 50 ]; then echo 0; else echo 5; fi
```

Save the following check as `tests/shipping.sh`. It asks for the price just below, at and just above the threshold.

```sh file=tests/shipping.sh
set -eu
test "$(sh src/shipping.sh 49)" = 5
test "$(sh src/shipping.sh 50)" = 0
test "$(sh src/shipping.sh 51)" = 0
```

Run `sh tests/shipping.sh`. The command exits with status 1 at $50. Commit both files to the repository's base branch so the run starts with that failure.

## Define the workflow

Save the following file as `.yunta/workflows/shipping.yaml`. The project directory holds team workflows. The personal equivalent is `~/.yunta/workflows/`.

```yaml workflow=shipping
version: 1
description: Check the free shipping threshold before review.
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  fix:
    kind: agent
    permissions: edit
    scope: ["src/**"]
    prompt: Apply free shipping to orders of $50 or more.
  shipping:
    kind: command
    run: test
    invariant: true
  review:
    kind: gate
    after: [fix]
    ask: always
    shows: [changes]
    message: Accept the shipping change?
    options:
      - { id: accept, label: Accept change }
      - { id: revise, label: Revise change, to: fix, max: 2 }
```

## Read the route

![The engine checks a scoped edit before a person can accept it.](../assets/flow.svg)

1. **`fix`** asks the `builder` runner to edit only `src/**`. The test lives under `tests/`.
2. **`shipping`** references the project's `test` command. An `invariant` stands alone in the graph. The engine applies it at delivery, including before a gate that shows changes on a new commit. Adding `after: [fix]` to this invariant makes it invalid.
3. **`review`** depends on `fix`. A passing judgment opens the diff for a person. `revise` sends it back to `fix` at most twice. A failed judgment takes the failure route, where `accept` is unavailable.

## Check, inspect and run

```sh
yunta check shipping
yunta show shipping
yunta graph shipping --format mermaid
yunta run shipping --json
```

The graph shows declared dependencies. A standalone check can appear disconnected because the engine schedules it at delivery. Open `yunta decide <run-id> --json` to see which choices are available. At review, accept the result or ask for a specific revision.

```sh
yunta decide <run-id> revise --text "Keep the $49 and $51 cases intact."
```

For an accepted change, run `yunta verify <run-id> --json`. [Compare the event trails](../example.md#read-the-trail) if the decision differs from what you expect.

## Make it your own

- **Start with a plan.** Run `yunta new feature --shape tasks`, then `yunta check feature`. The scaffold plans, asks for approval and implements tasks. Add a delivery step if you want a PR. See the [starter fix](../../packs/starter/workflows/fix.yaml) for an example.
- **Pass data between steps.** A command's `reads` can expose upstream context through the read-only file at `YUNTA_CONTEXT`. Write declared command outputs to `YUNTA_OUTPUTS`. Yunta validates them together after the command exits. Use an agent for plans, specifications and recommendations.
- **Control failure.** Keep the default question while exploring. A budget decision can offer `grant` within policy or `stop`. For automated recovery, use a bounded retry or route to a repair step. [Fragua](../gallery.md#explore-fragua) shows both.
- **Edit visually.** In [Studio](web.md#edit-a-workflow-in-studio), inspect a node and its YAML together. A save compares your revision with the current file. If someone else saves first, reload and reapply your changes.

[Look up the language](../reference/language.md) · [Package your workflow](writing-packs.md)
