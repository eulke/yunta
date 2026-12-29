# Fix the Reported Issue With Red-to-Green Proof

Diagnose and fix the reported issue in a single confined session using `plan: self`, proving the defect fails on the base commit and passes after your fix.

## Request

${inputs.request}

## Procedure

1. Inspect the relevant source files and tests to identify the exact root cause.
2. Submit a concise `tasks` plan via `submit` (output `tasks`):
   - Keep it as small as the fix: the claim, the reason, what stays as it is, and the steps. "How to write a plan" in your contract says what each part is for.
   - Define a tight `scope` containing only the files needed for the fix and its regression test.
   - Include at least one non-guard criterion (`cmd`, `run`, or `gone`) that **fails on the unmodified base commit** (`red-at-base`) and names its `proof` file(s).
   - List each concrete change in `changes` (`at`, `what`, and optional `code` outline).
   - Use `patch_submission` if the engine refuses a single step or criterion so you do not re-emit the whole plan.
3. Implement the minimal root-cause fix and regression test in the files your plan names:
   - Never edit protected paths (`.git`, `.yunta`, configured `judges`).
   - Never add compiler/linter silencers or weaken/skip existing assertions.
   - A test that expects what the request changes is another case: change it with the behavior, and when your plan does not name that test, say so with `go_outside_plan` as `{ path, expected, expects }`, what it expected and what it expects now. Never change what a test expects so that a check passes.
   - When the work needs a file your plan does not name, call `go_outside_plan` with the file and why before you edit it.
4. Run `check` to verify every criterion of the plan, guard, and tree audit passes cleanly. Fix any red item before ending your turn.
5. If a criterion proves unreachable or contradicts repository invariants, call `contest` with the exact criterion and explanation.

## Closing Checklist

- `tasks` plan accepted via `submit`.
- Every carried person note answered via `answer_note` (when present).
- `check` returns green, every changed file is one your plan names or one you said why with `go_outside_plan`, and there are zero silencers.
