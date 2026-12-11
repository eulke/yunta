# Analyze Test Gaps or Flaky Test Root Causes

Inspect the repository in read-only mode (no edits, no network) to identify concrete coverage gaps or root causes of test flakiness for the request below.

## Request

${inputs.request}

## Procedure

1. Inspect the production paths, existing tests, and any failure logs or nondeterminism sources (wall-clock sleeps, port collisions, shared global state, unstable map ordering, unseeded randomness).
2. Identify the exact test files inside `workspace.test_paths` to add or stabilize.
3. Verify each planned test targets real behavior and edge cases without weakening existing assertions or masking production bugs.

## Required Output

Submit `plan` via `submit` detailing:
- Target test file paths (strictly inside `workspace.test_paths`).
- Root cause of each flake or exact uncovered edge case.
- Concrete test cases and assertions to add or stabilize.

Answer any carried person notes via `answer_note` before ending your turn.
