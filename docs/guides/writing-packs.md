# Share workflow packs

Packs bundle reusable workflows, prompt templates, and skills alongside an explicit capability manifest (`pack.yaml`) and a SHA-256 lockfile (`packs.lock`).

## Create a pack

Scaffold a starter pack in the project (`.yunta/packs/`) or personal store (`~/.yunta/packs/` with `--global`):

```sh
yunta pack new my-pack
```

A pack directory contains:

- **`pack.yaml`** — declares `name`, `publisher`, `version`, `yunta` version constraint, `contents` (every workflow, prompt, and skill path), and `capabilities` (any commands, network hosts, or MCP tools requested).
- **`workflows/*.yaml`** — workflow definitions checked by `yunta check`.
- **`prompts/*.md`** — prompt templates referenced by those workflows.

## Install, update, and audit packs

Five official packs (`starter`, `fragua`, `bugfix-repro`, `merge-repair`, and `test-coverage`) ship directly inside the `yunta` binary and install by name or from a local directory. Both `yunta/fix` and `yunta/fragua` offer a local-branch completion option alongside PR publication, and `bugfix-repro` confines reproduction edits to `workspace.test_paths` (auto-detected by `yunta init`).

```sh
yunta pack add fragua
yunta pack list
yunta pack update fragua --yes
yunta pack audit
yunta pack audit --run <run-id>
```

### Integrity checks enforced on every pack operation

- **Slug and containment:** Pack names must be a single ASCII slug segment with no path separators or `..`; target directories stay inside the canonical pack root, and symlinks fail closed (`pack_symlink`).
- **Complete manifest coverage:** Every file inside the pack directory must be declared in `pack.yaml`.
- **Explicit overwrite confirmation:** Replacing or updating an installed pack requires `--yes` (`pack_confirmation_required`).
- **Locked SHA-256 digests:** Installation computes the tree digest and writes `packs.lock` atomically; `yunta pack audit` (and `--run <run-id>`) detects unexpected file drift or tampering. Remote callers cannot access or mutate personal host packs (`--global`).

## Verify before sharing

Review declared capabilities with any team installing the pack, verify the locked digest after installation, and run `yunta check yunta/fragua` against the target project's runners. In a Yunta source checkout, `cargo xtask packs` validates all bundled packs.

[Workflow gallery](../gallery.md) · [Require signed packs](ingestion-and-adoption.md#signed-packs-and-gradual-adoption-levels) · [Write a workflow](writing-workflows.md)
