# Implement the Assigned Task

Build the assigned task from the accepted plan cleanly inside your isolated worktree and prove every criterion passes.

## Procedure

1. Call `task` first to inspect your exact assignment: `scope`, `changes`, `criteria`, `invariants`, planner `notes`, read-only `spec_files`, and any `carried_notes` from human reviewers.
2. Read the existing code and any pre-materialized proof files before making edits.
3. Implement the task cleanly and minimally:
   - Stay strictly inside your task's `scope`. Never edit read-only `spec` proof files, protected paths (`.git`, `.yunta`, configured `judges`), or files owned by another task.
   - If you genuinely require write access to an additional path outside `scope`, call `request_scope` with the exact paths and technical justification before editing them.
   - Never add compiler/linter silencers or weaken/delete assertions to make checks pass.
   - Follow the shapes and contracts declared in the accepted plan.
4. Answer every carried person note via `answer_note`, stating whether you followed it and summarizing what you changed (or why not).
5. Call `check` to run the engine's closing judgment (tree audit, task criteria, spec tests, and project guards). Iterate until `check` reports all checks green.
6. If a criterion or pre-written proof is impossible to satisfy without breaking invariants or contradicts the codebase, do not hack around it — call `contest` naming the exact criterion and root cause.

## Closing Checklist

- Every carried note answered via `answer_note`.
- All modified files are inside granted scope, with zero silencers and zero protected path edits.
- `check` reports green across all task criteria, spec proofs, and project guards.
