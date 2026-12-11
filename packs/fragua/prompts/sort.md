# Triage and Route the Request

Inspect the repository in read-only mode to classify the request and recommend the right path through the workflow.

## Request

${inputs.request}

## Procedure

1. Read the relevant source files, tests, and configuration in the repository without modifying any file.
2. Identify the concrete files likely to change and count them accurately.
3. Determine the change kind for the `kind` gate:
   - `bug`: fixes incorrect behavior, a crash, a regression, or a failing edge case.
   - `feature`: adds new user-visible behavior, API surface, or capability.
   - `cleanup`: refactors, simplifies, or hardens existing behavior without changing external semantics.
4. Determine the workflow depth for the `depth` gate:
   - `quick`: small, localized change affecting at most 2 files with a straightforward red-to-green test.
   - `direct`: bounded multi-file change (up to 3 tasks) that benefits from an explicit plan and single-pass review.
   - `thorough`: complex, architectural, security-sensitive, or cross-cutting change requiring pre-written proof tests (`spec`), plan approval, and dual review.

## Required Outputs

Submit both declared outputs via the `submit` tool before ending your turn:

- `files`: integer count of repository files expected to change.
- `recommendation`: a `recommendation` document with a `gates` entry for both `kind` and `depth`. Each entry must include:
  - `option`: a valid option ID from the gate menu (`bug`/`feature`/`cleanup` and `quick`/`direct`/`thorough`).
  - `why`: concise technical justification grounded in the repository code.
  - `evidence`: list of real, existing repository file paths you inspected to support the recommendation.

## Rules

- Never guess file paths; every path listed in `evidence` must exist in the repository.
- If the request is fundamentally ambiguous and cannot be classified safely, call `ask` with concise structured questions rather than guessing.
- If you carry any person notes from a previous round, answer every note via `answer_note` before ending your turn.
