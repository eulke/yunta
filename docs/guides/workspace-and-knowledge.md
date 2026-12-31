# Organize projects in a workspace

A workspace groups registered projects around a product. A project can appear in several workspaces without copying its repository or history. Each run writes to one project. A Git worktree isolates its checkout.

A personal daemon can run directly in the current repository. Skip workspace setup if you only need [Git naming](#name-branches-and-worktrees).

## Create a workspace

**Plan access before the first save.** Saving the first organization or workspace activates project access checks across the entire server, including unassigned projects. Remote members lose access to projects without grants. Keep an unscoped administrator available during setup. Removing the last record keeps these checks active.

1. Register each project on the server. For example, run `yunta project add shop /srv/shop` and `yunta project add mobile /srv/mobile`.
2. Open **Workspaces** on Desktop (or **New workspace** in the web header). Enter a name and a stable ID such as `checkout`. Select both projects.
3. Add members and their access to each project (individual subjects, `group:<id>`, `team:<id>`, or `bridge:<name>`), assign an organization or delegated administrators as needed, choose [knowledge sources](knowledge-sources.md), and declare published operations or [rules for what comes from a bridge](bridges.md#route-work-with-workspace-automations).
4. Choose **Create workspace**. Switch projects in the workspace picker and open **Work** to check what each person can see.

On Desktop, open **Workspaces** to manage **Workspaces**, **Organizations**, **Teams** and **Linked accounts**, or switch to **Advanced JSON** to validate and edit raw definitions. Desktop enforces your server scope:

- Server administrators manage organizations, teams, and workspaces across the server, and say [whose each account of a tool is](bridges.md#link-the-accounts-of-people).
- Organization owners update their organization's name and owners, plus teams and workspaces bound to that organization.
- Delegated workspace administrators update the members and the defaults of their workspace without deleting it.
- Starting runs requires an effective project grant (`project_access`), separate from administration rights.

For a repeatable setup, save a workspace as `checkout.json` and run `yunta workspace save checkout.json`. This example grants Alice access to run workflows on the shop and read the mobile project.

```json
{
	"id": "checkout",
	"name": "Checkout",
	"projects": ["shop", "mobile"],
	"members": [
		{"subject": "alice", "project": "shop", "access": "run"},
		{"subject": "alice", "project": "mobile", "access": "read"},
		{"subject": "group:checkout", "project": "mobile", "access": "run"}
	],
	"automations": [
		{
			"id": "store-channel",
			"source": "slack",
			"pattern": "*",
			"project": "shop",
			"conditions": {"facts": {"channel": "T012/C345"}}
		}
	]
}
```

Use the subject from the authenticated session. Prefix an identity provider group with `group:`, and a bridge that works [by itself](writing-bridges.md#act-by-itself) with `bridge:`. The rule sends what people ask in one Slack channel to the shop. The account of a person in a tool is not part of a workspace: [link it once](bridges.md#link-the-accounts-of-people) and it counts in all of them.

Use `yunta workspace list --json` to read the saved object and include its current `revision` in the next save. If another administrator saves first, reload the object before editing. Remove operation references before deleting a consumer with `yunta workspace remove checkout --revision <revision>`. Remove all workspace references before changing a project's registration.

In the web app, open **Workspace → Automations** and choose a source for your rule. When you can manage the connection or edit its links, the rule suggests values from its active links to this workspace. Choosing a project narrows the suggestions. For example, choose **Add Repository** and search for a linked repository, or type a pattern such as `acme/*`. Each fact accepts one value or pattern. The rule keeps working with the saved text when suggestions are unavailable.

## Resolve and confirm a request

Choose **Delivery → Work items** on Desktop or web, or submit from the CLI. The following example assumes the projects offer a workflow named `review`.

```sh
yunta work submit checkout "Review mobile totals" --workflow review --key order-42
yunta work list --workspace checkout
yunta work respond <work-id> select --project mobile
yunta work respond <work-id> start
```

On Desktop, open **Delivery → Work items** to handle requests:

1. Filter by workspace or choose **New work item** to submit a local workflow or a published team operation with any declared inputs.
2. Choose **Diagnose target** to preview matching projects and workflows without starting a run.
3. Select an item to inspect its history and linked runs, select a project, confirm preflight before starting or accepting/declining a handoff, or continue it into a defined initiative. When an owning team receives a published operation request, Desktop shows the server-supplied operation inputs read-only in the work item detail, before **Accept and run**, and in decision review before approving a pending external data gate.

Open **Delivery → Initiatives** to define and check initiatives with local or published-operation stages, reference public `${stages.<id>.outputs.<key>}` values, start an initiative standalone or from a work item, and track stage status and exported outputs.

Use the same key and request to retry a submission. A request can wait for a project before any run exists. Select only when Yunta offers choices. A project name in the request can suggest one visible choice. You still confirm the target. An explicit project outside your grants stops the request.

To start directly, run `yunta run review "Check totals" --workspace checkout --project shop`. Check the repository, workflow and write scope at preflight. Dynamic scope means that the plan or its steps determine additional paths. The run and receipt retain the original target and show observed changes. Local repositories use a stable digest without exposing a machine path.

For work in multiple repositories, [coordinate an initiative or request another team's help](cluster-and-initiatives.md#request-work-from-another-team).

## Name branches and worktrees

Give a branch the same key your team uses in its tracker, such as `PAY-42`. A run keeps its ID even if someone renames its branch. For shared project instructions, see [knowledge sources](knowledge-sources.md).

## Preview a name

Preview any naming convention against live local branches before running a workflow:

```sh
yunta workspace preview \
  --template 'feature/${work_item.key?}-${slug(work_item.title)}' \
  --key PAY-42 \
  --title 'Add Idempotency Keys'
```

Look for the key and the slug of the title in the result. Try again without the key to check the optional part. In **Settings → Projects**, choose the checkout and open **Environment** to preview your convention before saving it under `workspace.branch.template`.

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

Each run works in a folder and on a branch of its own, also when your templates name both after an item and several runs work on it. A run leaves every name in use alone. It can belong to a run of any project of the daemon, live or over, or be a folder or a branch you made yourself. A branch that only a remote has is in use too, because a pull request can still stand on it.

Every resolved branch passes through a seven-step Git reference sanitizer enforcing `git check-ref-format`, protected-branch exclusions, and reference-hierarchy collision checks (`feature/a` vs `feature/a/b`):

1. Try the primary `branch.template`.
2. On collision with an existing branch, try `branch.fallback_template`.
3. On a second collision, apply `final_tiebreaker` (`ulid` suffix or explicit `fail`).

The folder follows the same steps. It takes the name that `workspace.worktree` gives, then `${project.slug}/${run.short_id}-wt`, and then that name with the run's short ID after it. A preview counts the folders and branches in use, so it shows the names the next run gets.

If someone manually renames a run's branch in Git, Yunta detects the rename, appends a `branch_rebound` event to the run log, and keeps `yunta status` and replay accurate.

[Check your project settings](configure.md) · [Recover or clean up a worktree](recovery.md)
