# Choose a workflow

Start with the outcome you need. Each link opens the actual workflow definition so you can inspect its permissions, decisions and delivery step before you run it.

## Pick a starting point

| Your goal | Workflow | Where you take part |
| --- | --- | --- |
| Fix a small bug | [`yunta/fix`](../packs/starter/workflows/fix.yaml) | Inspect the tested change and ship a PR or request a revision. |
| Review changes | [`yunta/review`](../packs/starter/workflows/review.yaml) | Read findings and accept them or ask for another pass. |
| Reproduce a report | [`yunta/bugfix-repro`](../packs/bugfix-repro/workflows/bugfix-repro.yaml) | Approve the analysis before an agent writes a reproduction in `tests/**` and opens a PR. |
| Stabilize a test | [`yunta/test-coverage`](../packs/test-coverage/workflows/test-coverage.yaml) | Review the test plan. Edits stay within configured `workspace.test_paths`. |
| Adapt review depth to the change | [`yunta/fragua`](../packs/fragua/workflows/fragua.yaml) | Choose a depth and review the result. Thorough work includes a plan gate. |
| Repair a queued PR | [`yunta/merge-repair`](../packs/merge-repair/workflows/merge-repair.yaml) | Review a repair against the queue's baseline on the existing branch. |

`yunta init` installs the starter pack. The other packs live in the [source tree](../packs). [Install and audit](guides/writing-packs.md) the pack you want before checking its workflows. The [merge queue](guides/environments-and-merge-queue.md) supplies the inputs for a repair.

## Explore Fragua

Fragua starts with `sort`, a recommendation about the work. The `kind` and `depth` gates determine how it proceeds. The routes below show a clean pass with the shipping choice set to `ship`.

| Depth | Route after choosing depth | When to use it |
| --- | --- | --- |
| Quick | `change` → `ship` → `pr` | A small edit. The task step makes its own plan. |
| Direct | `plan` → `implement` → `review-direct` → `ship` → `pr` | A plan with up to three tasks and a separate reviewer. |
| Thorough | `plan` → `spec` → `approve-plan` → `implement` → `review-thorough` → `ship` → `pr` | Agree on proof before implementation and use two reviewers. |

A quick change can move up when the file estimate exceeds two. A direct plan can move up when it grows beyond three tasks. The workflow evaluates `fits` as more information becomes available.

**A review finds a major issue.** The review routes to `fix-findings` and returns for another review, with at most two repair routes. All depths keep the delivery test. It is an invariant, so the engine schedules it separately from the forward route.

## Inspect a path without paying for a session

From a Yunta source checkout with the Rust toolchain, use the domain walker. It simulates routing with sample answers. It neither calls a model nor publishes a PR.

```sh
cargo run -q -p yunta-domain --example walk -- \
  packs/fragua/workflows/fragua.yaml \
  --config crates/domain/tests/fixtures/pack-config.yaml \
  --gate kind=bug --gate depth=thorough \
  --gate approve-plan=approve --gate ship=ship
```

Try `--major-finding` to see the repair route. For your own repository, inspect `yunta graph yunta/fragua --format mermaid` after installation.

[Write a smaller workflow](guides/writing-workflows.md) · [Configure the runners](guides/configure.md) · [Use the visual editor](guides/web.md#edit-a-workflow-in-studio)
