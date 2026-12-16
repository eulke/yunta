# Share a workflow pack

Packs bundle reusable workflows, prompts, and skills with an explicit capability manifest and a lockfile (`packs.lock`).

## Create a pack

Create a starter pack in the project (`.yunta/packs/`) or personal store (`~/.yunta/packs/` with `--global`):

```sh
yunta pack new my-pack
```

A pack directory contains:

- `pack.yaml` — declares `name`, `publisher`, `version`, `yunta` version constraint, `contents` (every workflow, prompt, and skill path), and `capabilities` (any commands, network hosts, or MCP tools requested).
- `workflows/*.yaml` — workflow definitions validated by `yunta check`.
- `prompts/*.md` — prompt templates referenced by workflows.

## Installing, updating, and auditing

The five official packs (`starter`, `fragua`, `bugfix-repro`, `merge-repair`, and `test-coverage`) are bundled directly into the Yunta binary and can be installed by name or from a local pack directory. Both `starter/fix` and `fragua` offer a local-branch completion option alongside pull request publishing so solo repositories work without forge credentials, `bugfix-repro` confines test reproduction edits to `scope: test_paths`, and `yunta init` detects and writes `workspace.test_paths` automatically.

```sh
yunta pack add fragua
yunta pack list
yunta pack update fragua --yes
yunta pack audit
yunta pack audit --run <run-id>
```

During installation, update, removal, or scaffolding, Yunta validates that every pack name is a single ASCII slug segment with no path separators or `..` segments, verifies that target directories stay inside the canonical pack root, checks that every file inside the pack directory is declared in `pack.yaml`, fails closed on any symlink (`pack_symlink`), requires `--yes` when replacing or updating an already-installed pack (`pack_confirmation_required`), computes the SHA-256 tree digest, and records the locked entry atomically in `packs.lock` (tolerating forward-compatible extension fields). Remote callers cannot access or mutate personal host packs (`global: true`). `yunta pack audit` recomputes the digest against `packs.lock` (and checks the workflow pack used by `--run <run-id>` when supplied), reporting any unexpected file modifications or drift.

## Check a pack before you share it

Review each capability request with the team that installs the pack. Check the locked digest after installation and use `yunta check yunta/fragua` to catch missing project runners. From a Yunta source checkout, `cargo xtask packs` validates the bundled packs and their workflows.

[Compare the bundled workflows](../gallery.md) · [Require signed packs](ingestion-and-adoption.md#signed-packs-and-gradual-adoption-levels) · [Write a workflow](writing-workflows.md)
