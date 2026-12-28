# Implement Quick Change Under Self-Planned Proof

Implement the requested change directly in a single confined session using `plan: self`, backed by red-to-green verification.

## Request

${inputs.request}

## Procedure

1. Inspect the affected code and tests to locate the exact root cause or insertion point.
2. Design a minimal, focused `tasks` plan (1–2 steps) and submit it via `submit` (output `tasks`):
   - Keep it as small as the change: the claim, the reason, what stays as it is, and the steps. "How to write a plan" in your contract says what each part is for.
   - Declare a tight `scope` covering only the files you need to edit.
   - Declare at least one non-guard criterion (`cmd`, `run`, or `gone`) that **fails on the base commit** (`red-at-base`) and names its `proof` file(s), or an explicit `unproven` rationale only when a step consists purely of guards.
   - Include concrete `changes` entries (`at`, `what`, and optional `code` outline).
   - If `submit` refuses a single step or criterion, use `patch_submission` to correct only the rejected field instead of re-emitting the entire document.
3. Implement the minimal fix or change strictly inside your declared `scope`:
   - Never modify protected paths (`.git`, `.yunta`, configured `judges`).
   - Never add lint/compiler silencers (`allow(...)`, `@ts-ignore`, `noqa`, etc.) or delete/skip existing assertions to make tests pass.
   - If you genuinely need to touch an additional file outside your scope, call `request_scope` with the exact path and reason.
4. Run `check` to execute the engine's closing judgment (tree audit, the plan's criteria, and project guards). Fix every red item until `check` reports green.
5. If a criterion turns out to be unreachable or contradicts repository invariants, stop and call `contest` with the exact criterion and explanation.

## Closing Checklist

- `tasks` plan accepted via `submit`.
- Every carried person note answered via `answer_note` (when present).
- All edits within scope, zero silencers, zero protected path edits.
- `check` returns green for all the plan's criteria and project guards.
