# Packs

A pack is a distributable, versioned bundle of workflows, skills, knowledge
and docs — never something that extends the engine itself, only content it
already knows how to run. A pack **declares** the roles it needs (a role name,
e.g. `reviewer`) and its own permissions ceiling (`declares:` in `pack.yaml`) —
never a concrete adapter, model or secret; the installing team resolves those
roles against its own `runners:`, so the same pack runs unedited on a team
that's all Claude Code and one that's all Codex. A role carries no permissions
of its own: `yunta check` refuses a `permissions:` key under `requires.runners`
by name, because no permission profile exists to hold it.

Nothing in the [workflow guide](guide.md) requires a pack — packs are a
distribution mechanism for sharing workflows and knowledge across projects,
not a prerequisite for writing one.

This repo ships two example packs at [`packs/`](../packs/) — `yunta/starter`
(two minimal workflows: a one-node `fix` and a fan-out `review`) and
`yunta/fragua` (the full reference pipeline: grill, a verified tasks document,
lint→fix, a baseline check, multi-runner review, the work held to its plan, PR).
Both install and remove
like any third-party pack; the engine treats them no differently, and
they're worth reading as concrete, working examples of everything below.
Setting a repository up in the application installs `yunta/fragua` as
`yunta pack add` would, once you have read its audit and confirmed it, from
this repository's `packs/fragua` at the tag of the binary's own version:
`https://github.com/eulke/yunta//packs/fragua@v<version>`, the tag alone
cloned, never the repository's history. A binary whose version is not tagged
yet finds no such tag, and the setup says why and writes the config alone.

## Installing and using a pack

```bash
yunta pack add github.com/acme/review-pack@v1.2.0
yunta pack add https://releases.example.com/packs/review-pack-v1.2.0.tar.gz
yunta pack add ../local-unpacked-pack
yunta pack list
yunta pack update acme/review-pack v1.3.0
yunta pack update acme/review-pack --from https://releases.example.com/packs/review-pack-v1.3.0.tar.gz
yunta pack remove acme/review-pack
```

`add` fetches the pack through one of three transports — Git (`@<ref>`), a
`.tar.gz`/`.tgz` archive (local file path or `https://`, with `http://` allowed
only on loopback hosts), or an unpacked local directory (no `.git` required) —
vendors it to `.yunta/packs/<publisher>/<name>/` (checked into the repo
alongside the team's own code — a pack's contents are versioned with your
history, not fetched fresh on every checkout), and records `{origin,
content_hash}` in `.yunta/yunta.lock` (schema version 2). Nothing updates
itself: `update` moves git-installed packs to a target `<ref>` (or a relocated
`--from <source>`) and moves archive or directory packs with `--from <source>`.
`list` re-hashes what's actually vendored on disk against `content_hash` in the
lock and says so if they've drifted — an offline, no-network way to confirm the
vendoring hasn't been tampered with or gone stale.

Git fetches run non-interactively with hooks disabled and low-speed timeouts
(`GIT_TERMINAL_PROMPT=0`, `credential.interactive=never`,
`core.hooksPath=/dev/null`, `http.lowSpeedLimit=1000`,
`http.lowSpeedTime=30`) so blocked networks fail fast instead of hanging.
Archive downloads require HTTPS off loopback (redirects to off-loopback
`http://` are refused) and bound size (`64 MiB` compressed, `4096` files, `16
MiB` per file). Every transport rejects symbolic links, hardlinks, special files,
absolute or `..` traversal paths, and `.git` directories before anything is
audited or vendored.

A pack that stands at a directory of a larger repository or archive is named
with that directory after a `//`, `<source>//<directory>[@ref]`:

```bash
yunta pack add github.com/acme/packs//review@v1.2.0
yunta pack add https://releases.example.com/packs/bundle.tgz//review
```

Only that directory is read, audited, hashed and vendored, exactly as a pack at
a source's root is; nothing outside it reaches your repo. The directory is named
from the source's root: one written absolute or with a `..`, one reached
through a symbolic link, or one the source does not hold is refused, naming the
source and why. A repository or a ref that begins with `-`, which git would
read as an option, is refused before anything is cloned, a source in
`yunta.lock` that `update` reads back among them.

### Corporate mirrors (`packs.mirrors`)

Environments behind firewalls or internal artifact proxies can rewrite source
URL prefixes in machine-only configuration (`/etc/yunta/config.yaml` and
`~/.yunta/config.yaml`, `org` winning over `user`):

```yaml
packs:
  mirrors:
    "https://github.com/acme/": "https://git.internal.example/acme/"
```

Mirror targets can point to an internal git server, an HTTPS tarball in an
artifact registry, or a local directory. `packs.mirrors` is ignored when
declared inside a repository's `.yunta/config.yaml`, and `yunta.lock` always
records the canonical source alongside the verified origin (`git` with
`{source, directory?, ref, commit}`, `archive` with `{source, directory?,
archive_sha256}`, or `directory` with `{path}`).

`add`, `update` and `remove` hold `.yunta/yunta.lock.held` from the moment
they read the lock to the moment they write it back, so two pack commands
started at once take turns and both of their entries stand. The file exists
only while one of them runs; one a crashed command left behind is taken over
by the next.

Once installed, a pack's workflows are addressable by `publisher/name` — the
name after the slash is the workflow's own file basename (as declared in
`pack.yaml`'s `contents:`), not the pack's own `name` field, so a publisher's
installed packs share one flat namespace:

```bash
yunta run acme/review
yunta check acme/review
```

The reference pack's workflow is `fragua.yaml`, so run it with
`yunta run yunta/fragua` after installing the pack.

The same form works inside a workflow (`use: acme/qa-review`), and an agent
a pack declares under `contents.agents` is named the same way in `agent:`
(`agent: acme/auditor`). A node's `skills:` list takes a bare name, which
resolves under `skills.paths`. Resolution always
tries the repo's own `.yunta/workflows/` first — a repo file at the same
`publisher/name` path always wins over the pack: a local workflow with the
same name shadows the one from the pack. `yunta list` reflects the same
two-layer view and the same shadowing.

Composition is scoped to a pack's own contents: a workflow shipped inside a
pack may freely `use:` another workflow from the *same* pack, but reaching
into a different pack, or back out to the repo, is rejected by `check` —
cross-pack composition is out of scope for v1.

A pack is code from someone else, and it can be audited by reading it:
`yunta pack audit acme/review-pack` prints a full static inventory of every
workflow it ships — every `bash`/hook/loop command, every context source and
exactly what it points at, permissions and required agent per node, `mcp`
servers reached, executors flagged as code, the repository paths a node's
`scope:` names, and each workflow's
**complete, untrimmed prompt text**. It's inventory, never a verdict: nothing here flags
content as "suspicious" — that would be trivially evadible and would only
give false confidence. Among what the pack declares, its `tests` row says
whether the pack ships its own tests under `.yunta/tests/` (same format
`yunta test` uses) and whether they pass, each case that failed under it.
`add` prints the same inventory before anything is vendored — nothing lands
in your repo unseen — and runs nothing of the pack on its own: the pack's
cases run only with `--run-tests`, after the install, so reading the audit
and confirming it never executes what is being audited. A pack that ships
a symlink anywhere in its own directory is refused as it is fetched, naming
the link, before its audit or anything else of it is read; one whose
`pack.yaml` names a publisher, pack or content path that would reach outside
the pack's own directory is refused before vendoring, and a prompt file a
workflow names outside it is never read.

`declares:` in `pack.yaml` is a ceiling, not a description, and `yunta check`
enforces it as one: a `prompt`/`loop` node inside a pack can never request a
session permission above what that pack's manifest promises — including a
node that declares no `permissions:` of its own, which still falls back to
the engine's own `edit` default and can exceed a `read-only` ceiling just the
same. Exceeding it fails `check` with an error naming the node, the pack and
both the declared and requested level; the same rule follows composition, so
a child workflow reached through `use:` from inside the pack is checked
against that pack's ceiling too. Declaring any `executors:` raises the bar
further, and how far is the installing team's own call:
`permissions.packs.executors` in the config (an org-ceiling setting — lower
layers only narrow it, never re-widen it) decides. `prompt`, the default,
refuses to install or update a pack that ships executable code unless
`--yes` confirms it, after the audit has shown exactly what the executors
are; `deny` refuses outright — no flag overrides a permissions ceiling;
`allow` installs without asking. `permissions.packs.publishers.allow`, when
non-empty, additionally restricts which publishers can be installed or
updated at all — a refusal names the config layer that declares the
restriction. `update` enforces both the same way `add` does: a new ref is
where new executor code first appears.

`requires:` is the mirror image of `declares:` — a floor the *installing*
team's own config must clear, not a ceiling the pack promises. `yunta doctor`
validates every installed pack's `requires:` against the merged config
alongside its usual adapter health check — see [adapters](adapters.md#yunta-doctor).
`yunta check` and `yunta run` refuse a workflow of the pack while the project
or the machine lacks what it requires — a runner with a candidate, an MCP
server, a program on `PATH` — since its run could not get past it. Nothing
here blocks `pack add`: a pack can be installed and configured for later,
same as an adapter that isn't set up yet doesn't stop `yunta init`.

What a pack's workflows ask the project's config for — a command by name, a
forge, a suite — is said once the pack lands: `pack add` lists every key a node
needs and the config leaves unset, whether a run is refused for it or leaves an
`optional: true` node out, and what this repository was detected to answer for
it. It refuses nothing for it; `yunta check` and `yunta doctor` say the same
later.

Starting a run from a pack's own workflow freezes exactly which pack version
produced it — publisher, name, the pack's own semver, and the commit recorded
in `yunta.lock` when the pack came from git — all in the run's manifest from
the moment it's created. `yunta pack update` afterward changes nothing about a
run already in flight: `resume` only ever re-reads that manifest, never the
vendored pack on disk again, the same immutability every other frozen field
(`workflow`, prompts, config) already has.

## Packs for every project

A pack you want in every project installs once, among the user's packs:

```bash
yunta pack add --global github.com/acme/review-pack@v1.2.0
yunta pack list --global
yunta pack update --global acme/review-pack v1.3.0
yunta pack update --global acme/review-pack --from ../review-pack.tar.gz
yunta pack audit --global acme/review-pack
yunta pack remove --global acme/review-pack
```

The user's packs live under the state root (`$YUNTA_HOME`, else `~/.yunta`)
in the layout a project's own packs have: each pack under
`~/.yunta/packs/<publisher>/<name>/`, recorded in `~/.yunta/yunta.lock`, and
held through `~/.yunta/yunta.lock.held` while a command changes them. The two
stores keep two locks, and a pack command acts on one: with `--global` the
user's, without it this project's alone. `pack add --global` writes nothing
under the project's `.yunta/`, and every command with `--global` (`add`,
`list`, `audit`, `update`, `remove`) runs from any directory, a repository or
not; outside one, `yunta` alone offers the user's packs by `p`. `pack new`
takes no `--global`: it writes a new pack beside the directory it runs in, in
neither store.

Every project reads its own packs first, then the user's:

- A project that installs a pack of the same `publisher/name` shadows the
  user's copy whole: nothing of that copy is read there, not even a workflow
  only it ships.
- A name (`publisher/workflow` in `yunta run`, `use:` and `yunta list`,
  `publisher/agent` in `agent:`) is answered by the repository's own files
  first, then by the project's packs, then by the user's. The first that
  declares it answers. Two packs of one store that declare it are ambiguous,
  as two of a project's packs are.
- So the user's packs never change what a name the project already resolves
  means: they only answer what the project leaves unanswered. A machine with
  no user's pack, or with no state root, behaves as it would without them.
- `pack list --global` run in a repository says which of the user's packs it
  shadows: such a row ends `this project reads its own copy`. Outside a
  repository nothing is marked.

Setting a repository up offers its pack, `yunta/fragua`, for this project or
for every project. While the fetch is in flight, the setup shows that
`yunta/fragua` is being fetched; if it is out of reach, `workflow` shows why
and `recover` points to `packs.mirrors`, `.tar.gz`/`.tgz` archives, or a
local directory, with `Enter` opening full error details and recovery
commands. Where the user's packs hold it already, the setup reads it there
and fetches nothing: it proposes that copy's roles and writes the
configuration alone, as `yunta init` does with no `yunta pack add` before it,
unless you choose this project, which promotes a copy locally from the user's
store through the full audit and lock pipeline with no network clone. Where
neither store holds it, every project installs it among the user's packs as
`yunta pack add --global --yes` does.

A pack is judged by its own manifest wherever it is installed. `yunta check`
holds a user's pack's workflows to the ceiling its own `declares:` sets and to
its own `requires:`, a prompt file that leaves the pack is refused, and a run
born from one of its workflows freezes the pack's version from its manifest and
its provenance from the user's lock. `yunta doctor` checks the `requires:` of every
pack the project reads, its own and the user's, and names a user's one so:
`pack acme/review-pack among the user's packs`.

The `org` [knowledge layer](guide.md#knowledge-layers) holds every file the
project's packs ship, then each file a user's pack ships whose name no project
pack ships.

A test case reads none of the user's packs: `yunta test`, and the cases
`pack audit` and `pack add --run-tests` run, see the project's packs alone, so
a case runs the same on every machine.

`permissions.packs` gates `add --global` and `update --global` as it gates a
project's install, read from the org and user config layers alone: the
repository a command happens to run in speaks for no other project, so its
`.yunta/config.yaml` neither allows nor refuses a pack every project reads.
Reading an installed pack applies no policy, in either store.

A repository workflow that `use:`s a user's pack resolves only where that pack
is installed: on a teammate's machine or in CI it is not found. Install a pack
the repository depends on in the project itself, where it is vendored and
versioned with the code.

## Creating a pack

A pack is a directory with a `pack.yaml` manifest at its root, plus whatever
workflows, skills, knowledge and docs it lists. `yunta pack new
<publisher>/<name>` scaffolds one at `./<name>` — a manifest, one verified
`example` workflow, a self-test config and case, and a README — then checks
and runs it, so the scaffold passes from the first command. Or copy the
shape of [`packs/starter`](../packs/starter) (the smaller of the two
examples) and adjust:

```text
my-pack/
  pack.yaml
  README.md
  .yunta/
    workflows/
      review.yaml
    tests/
      review.yaml
      fixtures/
        review.yaml
```

### `pack.yaml`

```yaml
name: review-pack
publisher: acme
version: 1.0.0
description: "A two-runner review workflow with a written rubric."
license: Apache-2.0
declares:
  permissions: read-only
  network: false
  executors: []
requires:
  runners:
    - name: reviewer
    - name: reviewer-alt
contents:
  workflows:
    - .yunta/workflows/review.yaml
  docs:
    - README.md
```

Field by field:

- **`name`/`publisher`** — the pack's identity, invoked as
  `publisher/name` everywhere (`yunta run acme/review`, `use:
  acme/qa-review`). Kept as two fields because they're independently
  meaningful: `permissions.packs.publishers.allow` matches on `publisher`
  alone, so every pack you publish under the same `publisher` shares one
  trust decision on the installing side.
- **`version`** — semver, for humans to read; nothing in `yunta pack`
  compares versions automatically (`update` always names an exact target
  ref), so this is a label you control, not something the tooling resolves
  against.
- **`declares`** — the ceiling your pack promises never to exceed.
  `permissions` is the highest `read-only|edit|full` any node inside the
  pack will ever request. Set it to the *lowest* value your workflows
  actually need — `check` enforces this as a hard ceiling on every
  `prompt`/`loop` node, including ones that don't set `permissions:`
  explicitly (which still fall back to `edit`). `network` is a ceiling of the
  same kind: it defaults to `false`, and while the pack declares it closed,
  `check` refuses a node inside the pack that sets `network: true`.
  `executors` lists any executable code you ship (empty means the pack is 100%
  declarative YAML and prompts, auditable by reading) — a non-empty list makes
  `add`/`update` require confirmation on the installing side by default.
- **`requires`** — the floor the installing team's config must provide:
  `runners` (the runner names your workflows use in `runner:`; a `permissions`
  key on one is refused by `yunta check`), `mcp_servers` (names
  your workflows reference under `context: { mcp: ... }`), `programs`
  (binaries your `bash`/hook steps start themselves and assume are on
  `PATH`). A capability the installing project provides — its lint, its
  tests — is not a program: name it as a project command instead (see
  below). None of this is
  enforced at install time — `yunta doctor` reports gaps, naming your pack,
  so an installing team can fix them before running anything, and `yunta
  check` and `yunta run` refuse your workflows until they do.
- **`contents`** — every path your pack ships, relative to the pack's own
  root: `workflows`, `skills`, `agents` (definitions a node or runner names
  in `agent:` — see [adapters](adapters.md#agents)), `knowledge` (a pack can be
  knowledge-only — an empty `workflows`/`skills` with a non-empty `knowledge`
  is a legitimate pack, e.g. an org-wide style guide with nothing to run),
  `docs`. A prompt file a workflow names is read relative to that workflow's
  directory. In a pack, a path that climbs out of the pack, in `contents` or in
  a prompt file, or is absolute, refuses the run at birth, naming the path.

### What to keep out

- **No adapter, model, or secret anywhere in the pack.** A workflow names
  roles (`runner: reviewer`); the installing team's own `.yunta/config.yaml`
  resolves those. A pack that hardcodes `runner: claude-code` couldn't run on
  a Codex-only team, which defeats the point of shipping a pack at all.
- **No tool of the installing repository.** A command your workflow runs to
  lint, test or build is the project's to choose: write
  `run: { command: lint }` and let the installing project declare what `lint`
  runs under `commands:` (see [project commands](guide.md#project-commands)).
  `yunta check` and `yunta doctor` tell the person installing your pack which
  names their config lacks. List a program under `requires.programs` only when
  your own `bash` step starts it.
- **No composition outside the pack's own contents.** A workflow inside your
  pack can `use:` another workflow from the same pack; reaching into another
  pack or back out to the installing repo is rejected by `check`.
- **No silent assumption about the installing repo's files.** A path a node
  reads through `files:` is a guess about repositories you have never seen.
  Declare the entry `{ path: <path>, optional: true }` when the node can do
  without the file — a missing optional file is marked in the session's
  context instead of failing the node — and name the files your pack reads in
  its README. `yunta check` and `yunta doctor` tell the person installing it
  which required ones their last commit lacks.
- **No repository layout in a scope.** `scope: ["src/**"]` holds only where
  the code sits there. A node that fixes what the run itself wrote declares
  `scope: run` — what the run
  changed so far, whatever the language or layout — and what must never be
  touched is the installing project's to say, under `permissions.paths.deny`
  (see [scope and permissions](guide.md#scope-and-permissions)). `yunta pack
  audit` lists every path a pack's scopes still name, so its author and the
  person installing it see the assumption.

## Testing a pack before sharing it

Give your pack its own `.yunta/config.yaml` — read only when the pack's own
tests run in isolation, never once it's vendored into someone else's project
(a project only ever resolves its *own* root config, never a nested pack
directory):

```yaml
runners:
  reviewer:
    - { provider: mock, model: mock-model }
  reviewer-alt:
    - { provider: mock, model: mock-model }
```

Then write cases under `.yunta/tests/`, same format any repo's own tests use
— see [`packs/starter/.yunta/tests/`](../packs/starter/.yunta/tests) for a
working pair:

```yaml
# .yunta/tests/review.yaml
workflow: review
fixture: fixtures/review.yaml
expect:
  final_state: finished
```

A workflow that declares `modes:` or required `inputs:` gets both from the
case — `mode: standard` and `inputs: { idea: "add dark mode" }` — see
[`packs/fragua/.yunta/tests/`](../packs/fragua/.yunta/tests) for mode-specific
cases.

`expect.nodes` names a node's state in the words `yunta status` prints for it:
`finished`, `failed`, `running`, `needs you` for one a gate holds, `waiting` for one
a limit's reset holds, `skipped` for a node the case's mode leaves out, and `never ran`
for one the run did not reach. A node the workflow
does not declare fails the case, naming it.

A case answers a gate the way a person does, under `decisions:`, by node id
and by the option that gate's own menu offers:

```yaml
# .yunta/tests/approved.yaml
workflow: review
fixture: fixtures/review.yaml
decisions:
  approve-plan: approve
expect:
  final_state: finished
```

The decision goes on the run's log and the run is handed back, so what it
reaches afterwards is what a real answer reaches — a promotion included, which
is what `final_state: promoted` asserts. A gate no entry names is a gate nobody
answers, and the run parks on it; each answer is spent once, so a workflow that
parks on the same gate twice stops there the second time.

A fixture describes what the run does, so every session it scripts has to be one
the run opens. A script nothing opened fails the case, naming which: two modes of
one workflow that open different sessions read different fixtures.

Every case runs in a copy of the pack's own `.yunta/` inside a fresh repository. A workflow whose nodes read
files (`files:`), take a `path` input or run the project's own toolchain
declares `worktree: <directory>` (relative to the case file): the directory's
contents become the sandbox's initial commit before any session starts, so
a scope diff only ever shows what the sessions changed.

Run them from inside the pack's own directory, or from anywhere with `--dir`:

```bash
cd my-pack
yunta test
yunta test --dir path/to/my-pack
```

This runs entirely against `mock` (see [adapters](adapters.md#mock-not-a-test-helper-a-first-class-adapter))
— no LLM, no network, deterministic — the same way the engine's own test
suite runs. `yunta pack audit` runs these same cases too and reports whether
they pass, so a clean `yunta test` locally is exactly what a consumer sees
with `yunta pack add --run-tests`.

To see the full audit inventory — and exercise the real install path — before
publishing anywhere, `yunta pack add` accepts any unpacked local directory (no
`.git` needed), a `.tar.gz`/`.tgz` archive, or a local git repo:

```bash
cd some-scratch-project
yunta pack add ../my-pack
```

## Publishing a pack

There's no pack registry yet (v1 doesn't have one) — a pack's source can be a
git repository (bare `host/path` shorthand like `github.com/acme/review-pack`
assuming `https://`, full URL, SSH `git@github.com:acme/review-pack`, or local
path), a `.tar.gz`/`.tgz` archive (HTTPS URL or local path), or an unpacked
local directory — followed by `//<directory>` for git and archive sources when
the pack stands below the root. "Publishing" today means: tag a release in a
git repo, publish a release tarball, or distribute an archive/directory for
internal mirrors.

A few conventions worth following, since consumers will `add`/`update`
against exactly what you do here:

- **Tag every release** (`v1.2.0`, matching `pack.yaml`'s own `version`) —
  `update` always names an exact ref, so an untagged pack forces every
  consumer to track a branch instead of a stable point.
- **Bump `pack.yaml`'s `version` in the same commit you tag** — `yunta pack
  audit`/`add` print this version straight from the manifest; a mismatch
  between the tag and the manifest is confusing for anyone reading the
  output.
- **Keep everything the pack ships under its own directory** — `pack.yaml`
  at that directory's root, beside the files `contents` lists, exactly the
  layout `add` vendors verbatim. A pack at the repository's root is named by
  the repository alone; one inside a larger repository, as `packs/starter/`
  is in this one, by the repository and its directory
  (`github.com/acme/packs//starter`), and a tag of that repository is its
  release.
- **Write the `README.md` you listed in `contents.docs`** — it's the first
  thing a `pack audit` reader (and a human deciding whether to `add` you)
  sees referenced; describe what the pack does and what roles a consumer
  needs to fill, not how it was built.

Consumers then install exactly what you published:

```bash
yunta pack add github.com/acme/review-pack@v1.2.0
```
