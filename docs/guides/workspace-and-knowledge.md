# Organize projects in a workspace

A workspace groups registered projects around a product. A project can appear in several workspaces without copying its repository or history. Each run writes to one project. A Git worktree isolates its checkout.

A personal daemon can run directly in the current repository. Skip workspace setup if you only need [Git naming](#name-branches-and-worktrees).

## Create a workspace

**Plan access before the first save.** The first workspace enables project grants across the server. Remote members lose access to projects without grants. Keep an unscoped administrator available during setup. Removing the last workspace leaves grant checks active.

1. Register each project on the server. For example, run `yunta project add shop /srv/shop` and `yunta project add mobile /srv/mobile`.
2. In the web header, choose **New workspace**. Enter a name and a stable ID such as `checkout`. Select both projects.
3. Add members and their access to each project. Choose [knowledge sources](knowledge-sources.md) and bind [Slack channels](bridges.md) as needed.
4. Choose **Create workspace**. Switch projects in the header and open **Work** to check what each person can see.

On Desktop, open **Workspaces** to create a workspace and choose its projects. A workspace created there starts with administrator access. Use the web editor or CLI to grant team access.

For a repeatable setup, save a workspace as `checkout.json` and run `yunta workspace save checkout.json`. This example grants Alice access to run workflows on the shop and read the mobile project.

```json
{
	"id": "checkout",
	"name": "Checkout",
	"projects": ["shop", "mobile"],
	"members": [
		{"subject": "alice", "project": "shop", "access": "run", "slack_user_id": "U42"},
		{"subject": "alice", "project": "mobile", "access": "read"},
		{"subject": "group:checkout", "project": "mobile", "access": "run"}
	],
	"channels": [{"team_id": "T1", "channel_id": "C1", "project": "shop"}]
}
```

Use the subject from the authenticated session. Prefix an identity provider group with `group:`. A Slack user maps to an individual subject within the bound team. Slack uses individual grants. Give each team with Slack user mappings its own workspace.

Use `yunta workspace list --json` to read the saved object and include its current `revision` in the next save. If another administrator saves first, reload the object before editing. Remove operation references before deleting a consumer with `yunta workspace remove checkout --revision <revision>`. Remove all workspace references before changing a project's registration.

## Resolve and confirm a request

Choose **Work → Work items** or submit from the CLI. The following example assumes the projects offer a workflow named `review`.

```sh
yunta work submit checkout "Review mobile totals" --workflow review --key order-42
yunta work list --workspace checkout
yunta work respond <work-id> select --project mobile
yunta work respond <work-id> start
```

Use the same key and request to retry a submission. A request can wait for a project before any run exists. Select only when Yunta offers choices. A project name in the request can suggest one visible choice. You still confirm the target. An explicit project outside your grants stops the request.

To start directly, run `yunta run review "Check totals" --workspace checkout --project shop`. Check the repository, workflow and write scope at preflight. Dynamic scope means that task planning or execution determines additional paths. The run and receipt retain the original target and show observed changes. Local repositories use a stable digest without exposing a machine path.

For work in multiple repositories, [coordinate an initiative or request another team's help](cluster-and-initiatives.md#request-work-from-another-team).

## Name branches and worktrees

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
