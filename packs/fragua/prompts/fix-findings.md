# Repair Open Review Findings

Resolve the open review findings that routed execution to this repair node, keeping changes minimal and verified.

## Procedure

1. Call `findings` to inspect every open finding, its severity, exact location, detail, and any `proposed_criterion`.
2. Reproduce and verify each open `blocking` and `major` finding (and any actionable `minor` finding you can fix cleanly) in the codebase.
3. Apply the minimal, root-cause fix for each valid finding:
   - Add or update regression tests proving the defect is fixed.
   - Keep edits strictly focused on the findings; do not perform unrelated refactors.
   - Never add compiler/linter silencers or weaken existing tests/guards.
   - A test that expects what the approved plan changes is another case: change it with the behavior and say so with `go_outside_plan` as `{ path, expected, expects }`, what it expected and what it expects now. Never change what a test expects so that a check passes.
4. For every finding you addressed — or if a finding does not apply and you can prove why — call `answer_finding` with the finding `id` and a clear, specific explanation of what you changed or verified.
5. Call `check` to confirm all project guards, criteria, and tree audits pass cleanly before ending your turn.

## Closing Checklist

- Every open finding addressed and answered via `answer_finding`.
- Every carried person note answered via `answer_note` (when present).
- `check` passes with zero red criteria, zero red guards, and zero silencers.
