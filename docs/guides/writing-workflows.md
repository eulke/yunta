# Guide: Writing Workflows

Workflows are YAML files checked statically before any session opens. Store project workflows in `.yunta/workflows/<name>.yaml` and personal reusable workflows in `~/.yunta/workflows/<name>.yaml`.

## Structure

Every workflow declares `version: 1`, `description`, optional `inputs`, `defaults`, and `nodes`:

```yaml
version: 1
description: Plan, approve, implement, and open a pull request.
inputs:
  request: { type: text, description: Change to build }
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  plan:
    kind: agent
    prompt: Write a verified task plan.
    outputs: { tasks: tasks }
  approve:
    kind: gate
    shows: [nodes.plan.tasks]
    options:
      - { id: approve, label: Approve plan }
      - { id: adjust, label: Adjust plan, to: plan, max: 3 }
  implement:
    kind: tasks
    plan: nodes.plan.tasks
    after: [approve]
    prompt: Implement the assigned task.
  tests:
    kind: command
    run: test
    invariant: true
  pr:
    kind: pull_request
    after: [implement]
```

## Command-node context and outputs

When a `kind: command` node declares `reads`, the engine materializes the upstream context into a read-only file and sets `YUNTA_CONTEXT` to its path inside the session directory. When a `kind: command` node declares `outputs`, the engine sets `YUNTA_OUTPUTS` to a regular JSON file path in the session directory and validates every declared scalar or document output (`findings`, `questions`, `text`) atomically after the command exits before recording `DocumentAccepted` or `FindingPosted` events in one transaction; `tasks`, `spec`, and `recommendation` documents require `kind: agent` nodes so engine plan, proof, and judge-approval invariants apply.

When a run hits a token or cost cap (`Cap`) under an `ask` failure route, the engine opens a cap decision offering `grant` (extending the run's token budget within any active organization policy ceiling) and `stop`.

## Static verification rules

Run `yunta check <workflow>` (or pass a file path) to validate all static rules:

- **Explicit node kinds:** every node declares `kind: agent | tasks | command | gate | pull_request | call`.
- **Writers declare scope:** every editing agent declares `scope` (explicit globs, `run`, `test_paths`, or `tree`).
- **Findings settle:** read-only review agents that can post findings must be followed by an `expect: open("major") == 0` criterion or a gate with `shows: [findings]`.
- **Known names:** every `runner`, `run` command, `after` node, and `nodes.<id>.<output>` reference resolves statically.
- **No unguarded cycles:** every loop back-edge (`to:`) terminates through an option `max` or a stopping condition.

## Safe compare-and-swap saves

`workflow.save` compares the caller's expected revision (`absent` or the SHA-256 hash read by `workflow.get`) under a lock before replacing the file atomically via temp-file rename. Stale revisions fail with `conflict` and modify nothing on disk. Project workflows and personal workflows (`--global`) stay isolated even when both layers contain a workflow of the same name.
