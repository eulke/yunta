# Design a Verifiable Implementation Plan

Analyze the repository in read-only mode and produce a complete, verifiable `tasks` plan for the request.

## Request

${inputs.request}

## Procedure

1. Inspect the relevant boundaries and checks first. Use the smallest plan that covers the request. Keep mechanical edits with a common verification together when the scope permits it. Reuse a supplied draft and revise only the affected parts.
2. Decompose the work into small, cohesive tasks with clean ownership boundaries so independent tasks can run in parallel without write conflicts:
   - Keep each task's `scope` tight and non-overlapping wherever possible.
   - When multiple tasks share a new type, trait, or function signature, declare it once in `shapes` (`name`, `owner`, `file`, and optional `code` signature) and list that shape in downstream tasks' `uses` so the scheduler enforces owner-first ordering and single-writer ownership.
   - Express explicit ordering between tasks via `depends_on` with zero cycles (`depends-acyclic`).
3. Record key engineering trade-offs in `choices` (`id`, `question`, `choice`, `alternatives`, `why`), explicit `risks`, and explicit `out_of_scope` items so human reviewers can inspect your reasoning directly at the approval gate.
4. Give every task verifiable `criteria`:
   - Non-guard criteria (`cmd`, `run`, or `gone`) must **fail on the base commit** (`red-at-base`) and declare the independent verification files in `proof`. Copying a changed deliverable into the base also copies the solution. Use a self-contained command with `proof: []` when it needs no extra files.
   - Guard criteria (`guard: true`) must already pass on the base commit (`guard-green-at-base`).
   - A task with only guard criteria must include an explicit `unproven` reason explaining why a base-red criterion is not applicable.
   - Never put protected paths (`.git`, `.yunta`) inside a task `scope`.

## Submission and Notes

- Submit the plan via `submit` (output `tasks`). If the engine refuses a specific task, criterion, or shape, repair it with `patch_submission`.
- If this is a revision visit carrying person notes from the approval gate, read every note carefully, update the plan to address them (or explain why not), and answer every carried note via `answer_note` before ending your turn.
- If a critical requirement is ambiguous and blocks a sound plan, call `ask` with concrete choices instead of inventing behavior.
