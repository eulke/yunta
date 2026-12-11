# Triage Bug Report and Design Minimal Reproduction

Analyze the bug report in read-only mode (no file edits, no network) and design a minimal, deterministic failing test case that reproduces it.

## Bug Report

${inputs.request}

## Procedure

1. Locate the affected module, entry point, and existing test harness in the repository.
2. Trace the failure mechanism from input to incorrect output or panic, distinguishing verified facts from hypotheses.
3. Identify the exact test file under `tests/` where a minimal failing reproduction belongs and the exact command that runs it.
4. Confirm the reproduction does not depend on external network access, wall-clock races, or unrelated repository state.

## Required Output

Submit `summary` via `submit` containing:
- Root-cause location (exact file paths and symbol names).
- Minimal input and reproduction steps.
- Target test file under `tests/` and the exact assertion expected to fail until fixed.
- Any open risks or assumptions for the human approver.

Answer any carried person notes via `answer_note` before ending your turn.
