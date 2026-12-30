# Workflow gallery and recipes

Start with the outcome you need. Every link in the table opens the real YAML definition in the repository so you can inspect its scopes, gates, and delivery step before running it.

## Bundled workflows

| Goal | Workflow | Human checkpoints and write boundary |
| --- | --- | --- |
| [Turn a repeated task into a workflow](guides/writing-workflows.md#build-a-workflow-from-an-example) | [`yunta/workflow-builder`](../packs/workflow-builder/workflows/workflow-builder.yaml) | Answer questions, review the YAML, and request changes. The builder has read access only. You choose when to save the draft. |
| Fix a bug with red-to-green proof | [`yunta/fix`](../packs/starter/workflows/fix.yaml) | Self-planned fix guarded by the project test invariant; `ship` gate opens PR or keeps local branch. |
| Review existing changes | [`yunta/review`](../packs/starter/workflows/review.yaml) | Read-only review; inspect findings and accept or request another pass. |
| Reproduce a bug before fixing | [`yunta/bugfix-repro`](../packs/bugfix-repro/workflows/bugfix-repro.yaml) | Read-only triage with `network: none` → human approval → reproduction confined to `workspace.test_paths`. |
| Add or stabilize tests | [`yunta/test-coverage`](../packs/test-coverage/workflows/test-coverage.yaml) | Plan review before edits; writes stay strictly inside `workspace.test_paths`. |
| Scale process to change risk | [`yunta/fragua`](../packs/fragua/workflows/fragua.yaml) | Adaptive depth (`quick`, `direct`, `thorough`) with optional spec gate and two independent reviewers. |
| Repair a failing queued PR | [`yunta/merge-repair`](../packs/merge-repair/workflows/merge-repair.yaml) | Repaired commit against the merge-queue baseline; requires fresh human approval on the repaired SHA. |

`yunta init` installs `starter` and `workflow-builder`. Install other bundled packs by name (`yunta pack add fragua`) and [verify their contents](guides/writing-packs.md) before use.

## Explore Fragua's three depths

`yunta/fragua` begins with a read-only `sort` step that recommends a `kind` and `depth`. Compare the forward paths when the shipping gate selects `ship`:

| Depth | Route after choosing depth | When to use it |
| --- | --- | --- |
| Quick | `change` → `ship` → `pr` | Small, self-contained edits (up to two estimated files). |
| Direct | `plan` → `implement` → `review-direct` → `ship` → `pr` | Multi-step changes (up to three planned steps) with a separate reviewer. |
| Thorough | `plan` → `spec` → `approve-plan` → `implement` → `review-thorough` → `ship` → `pr` | High-risk changes requiring approved proof specs before edits and two independent reviewers. |

Fragua uses `fits` expressions to escalate automatically when scope grows: a `quick` estimate exceeding two files moves to `direct`, and a `direct` plan with more than three steps escalates to `thorough`.

If a reviewer leaves an open `major` finding (`open("major") == 0` fails), Fragua routes to the standby `fix-findings` agent and re-runs review (up to `max: 2`). Every depth enforces the standalone `tests` invariant at delivery.

## Recipes for reliable workflows

### 1. Repro-first bug fix (protect tests from the fixer)

Split reproduction and implementation into two nodes with disjoint scopes:

- `repro` uses `scope: ["tests/**"]` (or `scope: test_paths`) to add a failing regression test first.
- `fix` uses `after: [repro]` and `scope: ["src/**"]`, so the editing agent physically cannot modify or weaken the test it must satisfy.

See [`packs/bugfix-repro`](../packs/bugfix-repro/workflows/bugfix-repro.yaml) for a complete pack built on this pattern.

### 2. Approve the plan before any code edit

Add a read-only `plan` agent that hands in a [plan](guides/web.md#read-a-plan) (`outputs: { tasks: tasks }`), followed by a human `gate` with `shows: [nodes.plan.tasks]` and a `revise` loop back to `plan`. Downstream `kind: tasks` nodes run only after approval.

### 3. Independent multi-model review

Use `role: reviewer` for one review or `roles: [reviewer, reviewer-alt]` for two. To require distinct providers or models, add `independence: provider` or `independence: model` to the two-reviewer step. Evaluate `context: [changes]` against `criteria: [{ expect: 'open("major") == 0', proves: No major finding remains open }]`.

## Preview a workflow graph before spending tokens

Validate and inspect any installed workflow locally without calling a provider:

```sh
yunta check yunta/fix
yunta graph yunta/fix --format mermaid
```

> [!TIP]
> From a Yunta source checkout with the Rust toolchain, you can also simulate routing decisions offline with the domain walker:
> `cargo run -q -p yunta-domain --example walk -- packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml --gate kind=bug --gate depth=thorough --gate approve-plan=approve --gate ship=ship` (add `--major-finding` to inspect the repair loop).

[Write a custom multi-phase workflow](guides/writing-workflows.md) · [Configure agent profiles and roles](guides/configure.md) · [Edit workflows visually in Studio](guides/web.md#edit-a-workflow-in-studio)
