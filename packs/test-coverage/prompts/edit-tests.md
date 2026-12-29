# Write or Stabilize Automated Tests

Implement the approved test additions or flake fixes strictly inside `workspace.test_paths`.

## Request

${inputs.request}

## Procedure

1. Review the approved test plan and any carried person notes.
2. Edit or add tests strictly inside `workspace.test_paths`:
   - Replace wall-clock sleeps, race conditions, or shared mutable state with deterministic clocks, isolated temp dirs, and explicit synchronization.
   - Never edit production code outside `workspace.test_paths`, protected paths, or configured `judges`.
   - Never weaken assertions, delete failing tests, or add compiler/linter silencers.
   - Change what an existing test expects only when the approved test plan says so, and say in your summary what it expected and what it expects now. Never change it so that a check passes.
3. Answer every carried person note via `answer_note` (when present).
4. Run `check` and verify all tests and project guards pass reliably before ending your turn.
