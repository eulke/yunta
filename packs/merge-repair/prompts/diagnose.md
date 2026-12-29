# Diagnose Merge Conflict or Integration Guard Regression

Inspect the conflict or failing integration guard of the pull request of branch `${inputs.branch-name}` against baseline commit `${inputs.guard-baseline-sha}` in read-only mode (no edits, no network). The checkout this step starts in holds the pull request's commit.

## Procedure

1. Inspect the merge conflict markers or failing guard output against `${inputs.guard-baseline-sha}`.
2. Identify every file involved, which semantic changes came from the PR branch versus the updated base branch, and which guard or inherited criterion regressed.
3. Propose the smallest possible repair that preserves both the PR's verified behavior (and all inherited criteria) and the updated base branch's invariants.
4. Never propose weakening, skipping, or deleting a guard or test assertion to restore green. When one of the branches changed a behavior on purpose and a test still expects the old one, name the branch, the test, what it expected, and what it expects now.

## Required Output

Submit `summary` via `submit` detailing:
- Exact failing files, conflict hunks, or red guard names.
- Root cause of the conflict or regression against `${inputs.guard-baseline-sha}`.
- Exact minimal repair plan and verification command(s) for the repair step.

Answer any carried person notes via `answer_note` before ending your turn.
