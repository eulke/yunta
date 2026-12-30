# Review Changes and Report Actionable Findings

Perform a thorough, adversarial read-only review of the run's changes against the request, accepted plan, and repository invariants.

## Request

${inputs.request}

## Procedure

1. Call `findings` to inspect any existing findings and answers from earlier review or repair rounds.
2. Inspect the full diff and surrounding code across every modified file, checking for:
   - Correctness bugs, missing edge cases, race conditions, or silent failure paths.
   - Contract mismatches between callers and callees, ignored fields or flags, and incomplete error handling.
   - Security or confinement regressions (injection, path traversal, secret exposure, weakened validation).
   - Dead code, duplicated logic, or weakened tests/assertions.
3. Answer for the tests that were there before the run. When your visit lists them, call `answer_test` for each one:
   - Agree when the approved plan changes the behavior the test checks, and the test only follows it.
   - Do not agree when the test was loosened, skipped, or removed so that a check passes, or when it checks less than before and nothing in the plan asks for that. Give the finding in the same call, and do not post it again.
   - A test inside a source file is not in the list, because its path does not tell it. When the change touches one that the plan does not ask to change, call `post_finding` and name it.
4. Maintain findings cleanly:
   - For each genuine defect, call `post_finding` with a concise `title`, concrete `detail`, accurate `severity` (`blocking`, `major`, `minor`, or `note`), exact `location` (file path + line number or document part), and — whenever testable — a `proposed_criterion` command that **currently fails** (`finding-fails-now`) and will pass once fixed.
   - For previously posted findings that were fixed or verified resolved in a repair round, call `withdraw_finding` with a clear explanation of how the fix resolved them.
   - For findings whose detail or severity needs refinement after new evidence, call `update_finding`.
5. Do not invent speculative nitpicks as `major` or `blocking`. Reserve `blocking` and `major` for real bugs, broken invariants, security issues, or unfulfilled requirements.

## Closing Checklist

- Every test your visit lists is answered via `answer_test`.
- Every open defect is recorded via `post_finding` with exact file/line evidence.
- Every resolved finding from earlier rounds is withdrawn via `withdraw_finding`.
- Any carried person notes are answered via `answer_note`.
