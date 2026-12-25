# Run a workflow from the shell

Use `yunta --help` to find commands and `yunta run --help` to see launch options. For a keyboard-driven queue, open the [terminal Inbox](tui.md).

## Try a local run

On macOS or Linux, use `yunta practice --dry-run` to preview the example. To keep it in a directory you can revisit, choose a new path.

```sh
yunta practice --directory ./practice
```

Check the destination and confirm. Yunta creates a Git repository, commits the example and checks its README without an AI provider. An attached run that waits for a decision returns exit code `3`. Keep the run ID. The command prints the next step.

Use `yunta decide <run-id> --no-tui` to read the question and available options in the shell. Use the command beside your choice. In this example, `accept` finishes the check and `repeat` asks Yunta to check again. When more than one decision is open, keep the `--decision` ID in the command.

Use `yunta status <run-id> --follow` to follow progress after a choice. Use `yunta read <run-id>` to read the run from top to bottom: what was asked, what each step did, and every answer. Once a receipt exists, check it with `yunta verify <run-id>`. A recorded decision and a verified receipt describe different steps.

## Check a launch before starting it

From the example repository, compare the static check with a launch check.

```sh
cd practice
yunta list
yunta check intro
yunta run intro --preflight
```

The preflight shows the base and destination, access to files, delivery conditions, warnings and any blockers. A successful check starts no run. Review the report and repeat the command without `--preflight` to launch. Use `--detach` on the launch if you want the ID immediately.

In your own repository, preview setup with `yunta init --dry-run`. Choose a workflow with `yunta list`, inspect its inputs with `yunta show <workflow>` and include the request and inputs in the preflight. For a registered project, pass the same `--project` and `--workspace` on both commands. Check the target before approving work. A read-only decision needs an authorized approver.

## Choose a provider for one run

For a workflow with provider steps, `--preflight` lists the runner at each path and its configured provider, model, effort and fallbacks. Automatic means the provider chooses the model. A quota warning describes an earlier attempt. A sign-in blocker needs attention before launch. Check remaining credits in the provider account. `yunta provider probe <id>` checks setup without sending a turn. Adding `--turn` spends tokens.

Keep the workflow defaults by omitting `--runner`. To change inherited steps only, add `--runner default=spare`. For an explicitly assigned step, use its exact path, for example `--runner fix/implement=spare`. Substitute a configured runner from the report. Repeat the flag for more editable steps. Keep fixed reviews intact. Recheck the same request with `--preflight` before launching. These choices leave the workflow and settings unchanged.

## Edit one setting

Check a field in the project layer, preview a change and save it.

```sh
yunta config get limits.parallel_runs
yunta config options limits.parallel_runs
yunta config set limits.parallel_runs 2 --dry-run
yunta config set limits.parallel_runs 2
```

Use `yunta config unset limits.parallel_runs` to inherit again. Add `--scope person` to edit personal settings locally. If another writer changes the file, review it again before retrying. Use `yunta config show` to inspect the merged configuration.

Use `yunta config options runners.builder.effort` to see the levels for the runner's CLI. Replace `builder` with a runner in the selected layer. For `runners.builder.model`, suggestions leave room for a custom ID. For `runners.builder.fallback`, list the runner names or provider IDs in retry order. Preview the array with `yunta config set runners.builder.fallback '["review","codex"]' --dry-run`. Check unresolved names before launch.

With `config options`, `--tsv` prints one candidate per line. `--json` includes the field rules, blocked reasons and whether choices are closed. An unavailable catalog leaves manual entry open. For a count, pass a whole number. Use units for durations such as `'1h 30m'`. A size accepts bytes or a value such as `16MiB`. Supply secret names only.

`yunta config save FILE` checks the full draft against the selected layer. Supply `--expected SHA256` to replace a specific revision. With `--force`, the save uses the revision read for the preview and stops if another writer changes it.

## Recover from a failed step

Use `yunta practice --failure` for an example that checks for a missing file. Inspect the failed attempt and exit status with `yunta status <run-id> --no-tui`, then read the options with `yunta decide <run-id> --no-tui`. Retry uses the same commit. Stop keeps the history. Use `yunta events <run-id>` for the timeline.

The failure menu shows the correction preflight to operators who can start a run. For a committed fix, start from the stopped run's project. Use `yunta run <workflow> --follows <stopped-run-id> --preflight` and check the new base and workspace. Remove `--preflight` to launch a separate run.

## Read a run and answer it

The commands below say in the shell what [the run's window](web.md#follow-a-run) shows on the screens.

```sh
yunta read <run-id>
yunta read <run-id> --plan
yunta changes <run-id>
yunta changes <run-id> src/retry.rs
```

1. Read the question with `yunta decide <run-id> --no-tui`. It shows what the question is about, then the options and the step that each one leads to.
2. Answer with your notes in the same command. The notes are recorded with the answer or not at all.

```sh
yunta decide <run-id> adjust --text "Keep the first five delays" --note task:cap "Name the constant after what it limits"
```

The command says which step reads the text and each note. To comment on lines of a changed file, write them before the part, as in `--note 4-9@changes:src/retry.rs "Say why the wait has a limit"`.

- `yunta say <run-id> "<message>"` writes to the agent at work, and `--interrupt` ends its turn. When several work at once, name one with `--session` and an ID from `yunta status <run-id> --json`.
- `yunta read <run-id> --step <node>` shows what the agents of one step said and did.

## Ask about a run

`yunta ask <run-id> "<question>"` asks what a run is doing, why, or what comes next. The answer reads the run and changes nothing in it.

```sh
yunta ask <run-id> "Why did the check fail?"
yunta ask <run-id>
```

Without a question, the command shows what you asked before and what you could ask. `Ctrl+C` stops the answer. The same chat is open in the browser and in `yunta tui`. [What it can do and what it costs](web.md#ask-about-a-run)

## Follow a finished run

`yunta run <workflow> --follows <run-id> "<request>"` starts the next request after a run that finished, with the same project, workspace and workflow. Any unique end of the run ID will do.

- If the earlier run left a change that is not in the project's base branch, the new run starts from that change, whether its pull request is open or closed or the change stays on the run's branch. What it delivers holds both changes. The gate that shows its changes and its pull request say `Includes the change of <run>`. That gate's diff shows only what the new run adds.
- If the earlier run stopped or changed nothing, but had started from the change of another run, the new run starts from that change too.
- If the base branch has that change, the new run starts from the base branch. Yunta reads the pull request from the forge before it decides, so a squash or a rebase counts. When the forge does not answer, the last state Yunta knows holds.
- If the change was merged on the remote and your base branch does not have it yet, Yunta fetches the remote's branch and starts the new run there. Your own branch stays where it is. When it has commits the remote's branch lacks, the new run starts from the change itself.
- With `--base REF`, the new run starts there.
- If the commit of that change is no longer in the repository, nothing starts. Name a branch with `--base`.

Add `--preflight` to see where the run would start. The earlier run stays as it is, and `yunta status <run-id>` of the new one names it.

## Use a script

Pass `--json` for protocol data or `--tsv` for tab-separated records. Redirecting standard output keeps the detailed stream view. Use `--no-tui` for a short terminal summary without opening a full-screen view. Inspect the [exit codes](../reference/protocol.md#cli-output-modes-and-exit-codes) before treating a waiting run as a failure.

[Connect an MCP client](mcp.md) · [Set up a repository](configure.md)
