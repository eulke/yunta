# Review Repository Changes

Perform a thorough, read-only review of the changes for the request below and record concrete findings for human settlement.

## Request

${inputs.request}

## Procedure

1. Call `findings` to check whether earlier rounds left open findings or repair answers.
2. Inspect the modified files and surrounding context for:
   - Logic bugs, unhandled edge cases, race conditions, or error-handling gaps.
   - Caller-to-callee contract mismatches, ignored flags or fields, and state consistency bugs.
   - Security regressions, validation bypasses, or unsafe defaults.
   - Dead code, duplicated logic, or weakened tests. For a test that was there before and expects something else now, ask whether the request changes that behavior or the test was changed so that a check passes.
3. Record each genuine issue via `post_finding`:
   - Provide an accurate `severity` (`blocking`, `major`, `minor`, or `note`), concise `title`, concrete `detail`, and exact file/line `location`.
   - Attach a `proposed_criterion` command that fails now (`finding-fails-now`) whenever the issue is objectively testable.
4. Withdraw any earlier finding that has been resolved via `withdraw_finding`, or refine it via `update_finding`.

## Closing Checklist

- All genuine defects reported via `post_finding` with exact locations.
- Resolved prior findings withdrawn via `withdraw_finding`.
- Any carried person notes answered via `answer_note`.
