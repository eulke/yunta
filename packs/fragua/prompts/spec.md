# Author Pre-Implementation Proof Tests (`spec`)

Write concrete, read-only proof files and executable verification commands for every step of the accepted plan before implementation begins.

## Request

${inputs.request}

## Procedure

1. Review the accepted `tasks` plan in your context and inspect the target test suites and conventions in the repository.
2. For each step of the accepted plan that agents build, author a `TaskSpec` entry in `spec.tasks[<id of the step>]`:
   - `files`: concrete test files (`path`, `content`) placed strictly inside that step's declared `scope` (never touching protected paths or another step's owned shape files).
   - `tests`: executable verification commands (`cmd`, `proves`) that exercise the behavior described by the step's criteria.
3. Ensure every test in `tests` genuinely **fails when its `files` are overlaid on the base commit** (`spec-red`):
   - A test that compiles and passes on the unmodified base commit will be refused by the engine.
   - A test that fails only due to an unrelated syntax error or missing import is weak proof — write clean, idiomatic tests asserting the exact target behavior, edge cases, and failure modes.
   - Never modify production source files in a `spec`; proof files become read-only inputs for the implementation sessions.

## Submission and Notes

- Submit the completed `spec` document via `submit` (output `spec`).
- If `submit` refuses an entry (such as `spec-covers-plan` or `spec-red`), fix the offending entry via `patch_submission`.
- If this visit carries person notes on the previous spec or proof files, update the affected proof files and answer every carried note via `answer_note` before ending your turn.
