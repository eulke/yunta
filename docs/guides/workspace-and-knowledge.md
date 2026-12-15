# Name branches and worktrees

Give a branch the same ticket key your team uses in [Jira or GitHub](bridges.md). A run keeps its ID even if someone renames its branch. For shared project instructions, see [knowledge sources](knowledge-sources.md).

## Preview a name

Preview any naming convention against live local branches before running a workflow:

```sh
yunta workspace preview \
  --template 'feature/${work_item.key?}-${slug(work_item.title)}' \
  --key PAY-42 \
  --title 'Add Idempotency Keys'
```

Look for the ticket key and the slug of the title in the result. Try again without the key to check the optional part. In **Settings → Project**, preview your convention before saving it under `workspace.branch.template`.

## Templates and helpers

Branch and worktree templates use `${...}` interpolation with pure string helpers:

- `slug(x)` — lowercase ASCII hyphenated slug
- `lower(x)`, `upper(x)` — case conversion
- `replace(x, from, to)` — substring replacement
- `trim(x)` — whitespace trimming
- `truncate(x, n)` — UTF-8-safe length limit
- `coalesce(a, b, ...)` — first non-empty value
- `present(x, template)` — emit `template` only when `x` is non-empty

Optional variables marked with `?` (for example `feature/${work_item.key?}-${slug(work_item.title)}`) drop cleanly along with adjacent separator punctuation when absent.

## Collision handling and branch rebinding

Every resolved branch passes through a seven-step Git reference sanitizer enforcing `git check-ref-format`, protected-branch exclusions, and reference-hierarchy collision checks (`feature/a` vs `feature/a/b`):

1. Try the primary `branch.template`.
2. On collision with an existing branch, try `branch.fallback_template`.
3. On a second collision, apply `final_tiebreaker` (`ulid` suffix or explicit `fail`).

If someone manually renames a run's branch in Git, Yunta detects the rename, appends a `branch_rebound` event to the run log, updates `active_branches`, and keeps `yunta status` and replay accurate.

[Check your project settings](configure.md) · [Recover or clean up a worktree](recovery.md)
