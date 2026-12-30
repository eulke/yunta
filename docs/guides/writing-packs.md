# Share workflow packs

A pack bundles reusable workflows, prompt templates, and skills. Its manifest is `pack.yaml`. When you install the pack, Yunta records its SHA-256 digest in `packs.lock`.

## Create a pack

Create an empty pack in the project (`.yunta/packs/`). Add `--global` to use the personal store (`~/.yunta/packs/`).

```sh
yunta pack new my-pack
```

Keep the metadata that `yunta pack new` generates in `pack.yaml` and edit its values for your project. List each file or its parent directory under `contents`, using paths relative to the pack root. For example, a workflow in `workflows/review.yaml` can read a template from `prompts/review.md`.

```yaml
contents:
  workflows: [workflows/review.yaml]
  prompts: [prompts/review.md]
```

Give each agent step a role. To ship a model you test with the pack, add a default such as `reviewer: { cli: codex, model: gpt-6.3-astra, effort: high }` under `defaults.roles`. A receiving project can assign `reviewer` to one of its own agent profiles without editing the pack.

## Install, update, and audit packs

`yunta init` installs `starter` and `workflow-builder` by default. Install another bundled pack by name or a local pack by directory. The [workflow gallery](../gallery.md) shows what each bundled workflow does and links to its definition.

```sh
yunta pack add fragua
yunta pack list
yunta pack update fragua --yes
yunta pack audit
yunta pack audit --run <run-id>
```

### What Yunta checks

- Choose a name that starts with a lowercase ASCII letter or digit. The rest can also include hyphens and underscores. Keep files inside the pack directory and leave out symlinks.
- Each entry in `contents` must match at least one file. Cover every file except `pack.yaml`, and list workflow prompts under `contents.prompts`.
- Use `--yes` to confirm an update or replacement.
- Run `yunta pack audit` to compare installed files with the manifest and locked digest. Personal packs (`--global`) are available only on the host.

## Verify before sharing

Run `yunta check local/review` for the example above. Replace `local` with the publisher from `pack.yaml` and `review` with the workflow filename without `.yaml`. Check how the target project [resolves each workflow role](../reference/language.md#workflow-roles-and-agent-profiles) and verify the locked digest after installation. In a Yunta source checkout, `cargo xtask packs` validates all bundled packs.

[Workflow gallery](../gallery.md) · [Require signed packs](ingestion-and-adoption.md#signed-packs-and-gradual-adoption-levels) · [Write a workflow](writing-workflows.md)
