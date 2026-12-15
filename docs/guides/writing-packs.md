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

From a Yunta source checkout, inspect the [Fragua manifest](../../packs/fragua/pack.yaml). To add the pack to another project, run these commands there with the path to your local copy in place of `./packs/fragua`.

```sh
yunta pack add ./packs/fragua
yunta pack list
yunta pack audit
```

During installation, removal, or scaffolding, Yunta validates that every pack name is a single ASCII slug segment with no path separators or `..` segments, verifies that target directories stay inside the canonical pack root, checks that every file inside the pack directory is declared in `pack.yaml`, fails closed on any symlink (`pack_symlink`), computes the SHA-256 tree digest, and records the locked entry in `packs.lock`. Remote callers cannot access or mutate personal host packs (`global: true`). `yunta pack audit` recomputes the digest against `packs.lock` and reports any unexpected file modifications or drift.

## Check a pack before you share it

Review each capability request with the team that installs the pack. Check the locked digest after installation and use `yunta check yunta/fragua` to catch missing project runners. From a Yunta source checkout, `cargo xtask packs` validates the bundled packs and their workflows.

[Compare the bundled workflows](../gallery.md) · [Require signed packs](ingestion-and-adoption.md#signed-packs-and-gradual-adoption-levels) · [Write a workflow](writing-workflows.md)
