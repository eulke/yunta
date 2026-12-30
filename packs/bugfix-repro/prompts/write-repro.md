# Write Minimal Failing Bug Reproduction Test

Implement the approved minimal reproduction test strictly inside `tests/**`.

## Bug Report

${inputs.request}

## Procedure

1. Review the approved triage summary and any carried person notes.
2. Write a clean, minimal, self-contained test strictly under `tests/**` that exercises the reported bug deterministically:
   - Never modify production code outside `tests/**`.
   - Never add compiler/linter silencers or weaken existing tests. A reproduction changes no behavior, so no existing test expects anything new: when one contradicts the bug report, say so in your summary and leave it as it is.
   - Keep assertions clear and specific so the failure message pinpoints the exact bug.
3. Answer every carried person note via `answer_note` (when present).
4. Run `check` to verify scope compliance, zero silencers, and clean test compilation.
