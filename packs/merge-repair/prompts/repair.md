# Apply Minimal Merge or Guard Repair

Apply the minimal repair to the pull request of branch `${inputs.branch-name}` against baseline `${inputs.guard-baseline-sha}` while preserving every inherited criterion and restoring all guards to green.

Work in the checkout this step starts in, which holds the pull request's commit. The merge queue pushes what this run delivers to `${inputs.branch-name}`: never switch to that branch, move it, or push.

## Procedure

1. Review the diagnosis summary and any carried person notes.
2. Resolve conflicts or fix the integration regression minimally:
   - Preserve the intent and verified assertions of both the PR branch and the updated target branch.
   - Never weaken, delete, or skip tests, guards, or criteria, and never introduce compiler/linter silencers.
   - A test that one of the branches changed on purpose, with the behavior it checks, is another case: keep what that branch expects, and say so in your summary. Never change what a test expects so that a guard passes.
   - Never edit protected paths (`.git`, `.yunta`, configured `judges`).
3. Answer every carried person note via `answer_note` (when present).
4. Call `check` and verify every guard and criterion passes cleanly before ending your turn so fresh human approval can review a fully green commit.
