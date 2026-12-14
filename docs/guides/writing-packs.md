# Guide: Writing and Auditing Packs

Packs bundle reusable workflows, prompts, and skills with an explicit capability manifest and a lockfile (`packs.lock`).

## Scaffolding a pack

Create a starter pack in the project (`.yunta/packs/`) or personal store (`~/.yunta/packs/` with `--global`):

```sh
yunta pack new my-pack
```

A pack directory contains:

- `pack.yaml` — declares `name`, `publisher`, `version`, `yunta` version constraint, `contents` (every workflow, prompt, and skill path), and `capabilities` (any commands, network hosts, or MCP tools requested).
- `workflows/*.yaml` — workflow definitions validated by `yunta check`.
- `prompts/*.md` — prompt templates referenced by workflows.

## Installing, updating, and auditing

Install or update a pack from a local directory path:

```sh
yunta pack add ./packs/fragua
yunta pack list
yunta pack audit
```

During installation, removal, or scaffolding, Yunta validates that every pack name is a single ASCII slug segment with no path separators or `..` segments, verifies that target directories stay inside the canonical pack root, checks that every file inside the pack directory is declared in `pack.yaml`, fails closed on any symlink (`pack_symlink`), computes the SHA-256 tree digest, and records the locked entry in `packs.lock`. Remote callers cannot access or mutate personal host packs (`global: true`). `yunta pack audit` recomputes the digest against `packs.lock` and reports any unexpected file modifications or drift.

## Bundled packs

The repository ships two verified packs under `packs/`:

- `packs/starter` — single-agent quick-start workflow.
- `packs/fragua` — adaptive quick, direct, and thorough software delivery workflow with plan review, pre-written proof specs, multi-runner review, and invariant delivery judgment.

Run `cargo xtask packs` to verify all bundled packs and their workflows cleanly.
