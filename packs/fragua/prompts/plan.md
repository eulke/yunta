# Design a Verifiable Implementation Plan

Analyze the repository in read-only mode and produce a complete, verifiable `tasks` plan for the request.

## Request

${inputs.request}

## Procedure

1. Inspect the relevant boundaries and checks first. Use the smallest plan that covers the request. Keep mechanical edits with a common verification together when the scope permits it. Reuse a supplied draft and revise only the affected parts.
2. Write for the person who approves it. They have not read this code, and before any step they want to know what will be different, why, what gets worse and how far they can go back. "How to write a plan" in your contract says what each part is for. What you decided and they could have decided another way is a choice, never a detail inside a step.
3. Divide the work into small, cohesive `steps` with clean ownership boundaries, so independent steps can run at the same time without write conflicts:
   - Keep each step's `scope` tight and non-overlapping wherever possible.
   - When multiple steps share a new type, trait, or function signature, declare it once in `shapes` (`name`, `owner`, `file`, and optional `code` signature) and list that shape in the `uses` of the steps that need it, so the scheduler enforces owner-first ordering and single-writer ownership.
   - Express explicit ordering between steps via `depends_on` with zero cycles (`depends-acyclic`).
4. Give every step verifiable `criteria`:
   - Non-guard criteria (`cmd`, `run`, or `gone`) must **fail on the base commit** (`red-at-base`) and declare the independent verification files in `proof`. Copying a changed deliverable into the base also copies the solution. Use a self-contained command with `proof: []` when it needs no extra files.
   - Guard criteria (`guard: true`) must already pass on the base commit (`guard-green-at-base`).
   - A step with only guard criteria must include an explicit `unproven` reason explaining why a base-red criterion is not applicable.
   - Never put protected paths (`.git`, `.yunta`) inside a step's `scope`.

## Submission and Notes

- Submit the plan via `submit` (output `tasks`). If the engine refuses a specific part, step, criterion, or shape, repair it with `patch_submission`.
- If this is a revision visit carrying person notes from the approval gate, read every note carefully, update the plan to address them (or explain why not), and answer every carried note via `answer_note` before ending your turn.
- If a critical requirement is ambiguous and blocks a sound plan, call `ask` with concrete choices instead of inventing behavior.
