# Apply Minimal Merge or Guard Repair

Apply the minimal repair on branch `${inputs.branch-name}` against baseline `${inputs.guard-baseline-sha}` while preserving every inherited criterion and restoring all guards to green.

## Procedure

1. Review the diagnosis summary and any carried person notes.
2. Resolve conflicts or fix the integration regression minimally:
   - Preserve the intent and verified assertions of both the PR branch and the updated target branch.
   - Never weaken, delete, or skip tests, guards, or criteria, and never introduce compiler/linter silencers.
   - Never edit protected paths (`.git`, `.yunta`, configured `judges`).
3. Answer every carried person note via `answer_note` (when present).
4. Call `check` and verify every guard and criterion passes cleanly before ending your turn so fresh human approval can review a fully green commit.
