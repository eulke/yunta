# Workspace Naming and Federated Knowledge

Yunta decouples run identity from Git branch and worktree naming and mounts Local and Git knowledge sources with deterministic precedence, RBAC enforcement, and commit-pinned receipt provenance.

## Configurable workspace naming

Runs are always tracked by their ULID `run_id` and internal worktree index (`r/<short_run_id>`), so teams can customize branch and worktree names freely without breaking run lookup.

### Templates and helpers

Branch and worktree templates use `${...}` interpolation with pure string helpers:

- `slug(x)` — lowercase ASCII hyphenated slug
- `lower(x)`, `upper(x)` — case conversion
- `replace(x, from, to)` — substring replacement
- `trim(x)` — whitespace trimming
- `truncate(x, n)` — UTF-8-safe length limit
- `coalesce(a, b, ...)` — first non-empty value
- `present(x, template)` — emit `template` only when `x` is non-empty

Optional variables marked with `?` (for example `feature/${work_item.key?}-${slug(work_item.title)}`) drop cleanly along with adjacent separator punctuation when absent.

### Collision handling and branch rebinding

Every resolved branch passes through a seven-step Git reference sanitizer enforcing `git check-ref-format`, protected-branch exclusions, and reference-hierarchy collision checks (`feature/a` vs `feature/a/b`):

1. Try the primary `branch.template`.
2. On collision with an existing branch, try `branch.fallback_template`.
3. On a second collision, apply `final_tiebreaker` (`ulid` suffix or explicit `fail`).

Preview any naming convention against live local branches before running a workflow:

```sh
yunta workspace preview \
  --template 'feature/${work_item.key?}-${slug(work_item.title)}' \
  --key PAY-42 \
  --title 'Add Idempotency Keys'
```

If someone manually renames a run's branch in Git, Yunta detects the rename, appends a `branch_rebound` event to the run log, updates `active_branches`, and keeps `yunta status` and replay accurate.

## Federated Local and Git knowledge

Teams mount shared standards, architecture notes, and playbooks as `local` directories or `git` repositories keyed by `source_id`.

### Precedence and anti-hijack protection

- Organization catalog sources may reserve precedence `900..=1000` and mark sources `required: true`.
- Project sources use precedence `0..899` and are refused if they attempt to reuse an organization `source_id` or claim reserved precedence.

### Metadata, security boundaries, and compilation

- Folders may include `_index.yaml` whose metadata (`mode`, `visibility`, `allowed_projects`, `area`, `applies_when`) inherits downward into child documents.
- Individual Markdown or text documents may narrow visibility or add `applies_when` attributes in YAML frontmatter.
- Scanning refuses symlinks and binary files (NUL bytes or invalid UTF-8) before indexing.
- Authorization (`allowed_projects`, `allowed_groups`, and document `visibility`) executes strictly before `applies_when` relevance matching.
- Compilation sorts documents deterministically by `(precedence DESC, source_id ASC, path ASC)` under the injection byte budget. Required organization sources enter first and fail explicitly on overflow; optional documents that exceed remaining budget degrade cleanly to `on_demand` with a compact index.

### CLI, MCP, and session tools

Manage and inspect mounted knowledge from CLI or MCP:

```sh
yunta knowledge sources
yunta knowledge sync
yunta knowledge resolve --project payments
yunta knowledge search "Ed25519"
yunta knowledge get org-security security/crypto.md --start 1 --max-lines 40
```

During agent sessions, the session bridge exposes `search_knowledge` and `read_knowledge` (supporting 1-based line-range slicing) under the same RBAC scope. Every Git knowledge mirror pins an exact commit SHA, and finished runs record consulted source pins in `Receipt.knowledge_pins` (visible via `yunta receipt`).
