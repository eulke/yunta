# Start a workflow from Claude Code or Codex

Use the Model Context Protocol (MCP) to start a Yunta workflow without leaving a conversation with your coding assistant. The assistant submits the request. Yunta runs the steps, checks the result and waits for any required decisions. You can use MCP without a bridge.

## Connect your assistant

[Install Yunta](configure.md#install-yunta) and check that `yunta` is on your path. From the project directory, run the command for your client.

For [Claude Code](https://code.claude.com/docs/en/mcp), register the server for this project.

```sh
claude mcp add --transport stdio yunta -- yunta mcp
```

For [Codex](https://developers.openai.com/codex/mcp/), add the server to your Codex configuration.

```sh
codex mcp add yunta -- yunta mcp
```

For another MCP client, choose the standard input/output transport (`stdio`), set the command to `yunta` and pass `mcp` as its argument.

Start a new session in the repository. For local runs, Yunta uses the directory where the client starts `yunta mcp` to identify the project. On Windows, [connect to a team server](server.md) instead.

## Check the connection and destination

Ask your assistant to use `workflow_list` and report which project it can see. If the tools are missing, check the command and working directory with `yunta mcp --help` and restart the client session. The server uses standard output for MCP messages. Run [shell commands](cli.md) in a separate terminal.

The server supplies a short guide on connection. Each tool description includes the minimum role. Tool responses include a suggested next step when one is available. Clients can read the protocol data in `structuredContent`. The suggestion performs no operation. When a call fails, the MCP error message carries the plain-English problem and recovery hint (or preflight issue summary on a refused start, plus `Fault ID` when an unexpected daemon fault occurs) while preserving JSON-RPC codes (`-32001` to `-32005`) and structured `data`.

For a new project, ask the assistant to preview `project_init` with `dry_run` set to `true`. Check the root, proposed configuration and provider before allowing a write. To add a workflow, check its source with `workflow_check`, inspect the diagnostics and approve `workflow_save` with `expected` set to `{"kind":"absent"}`. For edits, use `{"kind":"revision","sha256":"<revision>"}` with the revision from `workflow_get`. Read a conflict again before saving.

For a workspace, use `workspace_workflows` and `work_diagnose` to inspect routing. Check the intended project, workspace, inputs and write scope with `run_preflight` in launch mode. Ask the assistant to show any blockers and warnings before it calls `run_start`. The answer of `run_start` can hold a warning the check did not know, as when the start is the first to ask a provider for its models.

## Choose the models before launch

Ask the assistant which model each step starts with. In `run_preflight`, each seat in `execution.steps` identifies its role and agent profile. Match the seat’s `agent_profile` to a name in `execution.agent_profiles` to find its model and fallbacks.

> Show me the models `yunta/fragua` would use for this request. Then list the other versions I can pick, with their effort levels.

For the second part the assistant calls `provider_models`, which lists the models by provider with the levels each one takes and the ones your organization does not allow. Tell it your choice in your own words. It passes it in `models`, with the exact ID:

```json
{ "models": [
  { "provider": "claude", "model": "claude-opus-5-6", "effort": "high" },
  { "step": "review-direct", "provider": "codex", "model": "gpt-6.3-astra" },
  { "step": "review-thorough", "role": "reviewer-alt", "provider": "codex", "model": "gpt-6.3-astra" }
] }
```

The first entry covers the whole run, the second targets one step and the third targets a single reviewer. Use the workflow’s role name even if the project assigns it to a profile with a different name. The assistant repeats `run_preflight` with the choice and uses the same arguments for `run_start`. A wrong step, model or level comes back with what to write instead. The assistant leaves the models as they are when you ask for none.

A quota warning describes a recent refusal in this project. Resolve sign-in problems separately. To see how much of a plan is left, ask the assistant for `provider_quotas`. For credits, check the provider account. A `provider_probe` without `turn` checks setup. A probe with `turn=true` spends tokens and requires separate approval.

## Limit what a run may cost

Ask what the workflow usually costs, then say your limit:

> What did the last runs of `yunta/fragua` cost? Start this one with a limit of $25.

The assistant reads `workflow_usage` and passes your limit to `run_preflight` and `run_start`:

```json
{ "limit": { "cost": "$25", "tokens": "40M" } }
```

Write a cost, tokens, or both. `"none"` lifts a limit that is configured. The assistant sets none unless you ask.

- **When the run reaches its limit,** the assistant shows the amounts you can grant and what each one leaves. It answers with the one you choose, after you approve it.
- **Before the run reaches it,** ask to raise the limit. `run_grant_preview` shows the amounts and `run_grant` grants one.
- **To see prices,** `provider_prices` lists what each model costs and where the price comes from. `run_stats` adds up what your runs cost.

[How limits work](costs-and-limits.md#set-a-limit)

## Preview and save settings

For shared defaults, call `settings_list` and select a matching `owner` with `can_manage`. No project is required. Pass that owner to `settings_get`. Keep its source private, check the affected projects and use the same owner and source with `settings_edit`. Pass the resulting source and original revision as `expected` with that owner to `settings_save`. Review the scope before confirming. If the owner’s projects or settings change, read them again and repeat the preview.

For a project exception or a private file, use the file commands below.

1. Read `config_get` with `scope` set to `project` or local `person`. Keep the source and revision. Use the same project on every call.
2. Call `config_edit` with the scoped source and `edits: []`. In `structuredContent`, check field options, ranges and any `rules.blocked` reasons. Use `catalog` for the draft’s providers, agent profiles, role assignments, commands, environments and permitted secret names. An absent catalog means references remain unverified.
3. An agent profile’s `model` is a rule. Leave it out for the CLI's default, use a family such as `opus` for its newest version, or an exact ID to stay on it. `provider_models` lists them with the effort levels of each model. A `fallback` is an ordered list of agent profile names, provider IDs or models as `<provider>/<model>[:<effort>]`, such as `codex/gpt-6.3-astra:high`. Exclude the profile itself and duplicates. Review unresolved references before launch.
4. Pass the scoped source to `config_edit` with typed edits such as `[{"op":"set","path":["limits","parallel_runs"],"value":2}]`. Use `op=unset` without a value to follow the default again. Setting the same value explicitly keeps it even when the default changes. Inspect the preview privately. Share only the relevant settings and mask secrets.
5. An Admin calls `config_save` with the preview source and the original `expected` revision. Use `{"kind":"absent"}` for a missing file or `{"kind":"revision","sha256":"…"}` for an existing file.

Clients that save in one call must handle a confirmation step. A valid save or paid probe first returns `-32002`. Yunta checks the draft and its revision before issuing the save token. The save preview names the changed fields and omits values that may contain secrets. Review the target and compare the original and proposed values privately, especially commands and permissions. The token binds the request to this preview. The client must obtain your approval before repeating the identical arguments with the single-use `confirmation_token`. A change requires another preview. On a file conflict, reread the layer and reapply the edits before asking again.

## Try the retry backoff fix

In a [configured project](configure.md#check-readiness), ask your assistant to inspect the workflow first.

> Use Yunta to list the workflows in this project. Show me the steps in `yunta/fix` and wait for my confirmation.

Check that the workflow and repository match your intent. Then ask the assistant to start the run.

> Use Yunta to start `yunta/fix` with the request “Cap webhook retry backoff at 30 seconds without altering early attempts.” Give me the run ID.

## Review the same run

Ask the assistant to read that run, or open it in the [web app](web.md) with `yunta open <run-id>`. Use the same server and project. `run_thread` returns the run from top to bottom in the words every screen shows, and says whether it needs you. `run_plan` returns the plan in the same words, with the name that a note takes beside each part. `run_changes` returns the changed files and their lines, and `run_voice` what one agent said and did. Check the destination in `run_get`. Inspect the diff, checks, and any quoted operation inputs before you choose a route. If `can_resolve` is false, ask an authorized approver to review the decision.

## Ask about a run

Your assistant can answer from what it reads, or put the question to the [side chat](web.md#ask-about-a-run) of the run with `side_chat_ask`. The side chat uses your tokens, which no limit of the run counts, and changes nothing in the run.

> Ask the side chat of this run why the check failed. Show me the answer and what it is based on.

The answer grows. The assistant reads the rest with `side_chat_get`, and `side_chat_stop` ends it. A draft in the answer has not been sent. Read it before you let the assistant use it.

`run_get` and `run_receipt` say which model answered. `Opus 5.6 → Opus 4.8 (flagged request)` names the one you picked, the one that took its place and why. With `+` between them, the one you picked is back. [What the command line prints](cli.md#see-which-model-answered) is the same.

## Review a failure with your assistant

The assistant needs both `decision_get` and `run_get`. Ask it to match the step and show the base commit, the visits to the step and any missing diagnostics before offering a choice.

For local practice, run `yunta practice --failure` from a terminal and approve the proposed setup. Start the assistant from the example directory and give it the run ID.

> Read this run using `run_get`. Show me the failed step, how many times it ran and its last exit status. Use `decision_get` to inspect the open decision. Preview retry and wait for my answer.

When a session failed because its account ran out of quota or refused the model, ask to go on with another one. The assistant offers the versions of `provider_models` and passes your choice in `model`, to `decision_resolve` with `retry`, or to `run_resume` when the run stopped. The preview names the model before you approve it, and the answer names it again with anything a start would warn about.

The practice check exits with status 7 twice. A successful tool call means the assistant can read the result. The run still needs a decision. Retry uses the same commit. If the check needs a new commit, stop the run and [start a corrected one](../tutorial.md).

For a workspace correction, ask the assistant to read the stopped run with `run_get`. Use the same workflow, project, and workspace for `run_preflight` and `run_start`. Pass the stopped run ID as `follows` to both. Omit `work_item` so Yunta assigns a new one.

A finished run takes the next request the same way: pass its ID as `follows` with the text of the request. When the run starts from an earlier change and delivers it as well, the report's `follows.includes` names the run that made it, by the rules in [Follow a finished run](cli.md#follow-a-finished-run).

The first `decision_resolve` call omits `confirmation_token`. Its `-32002` response is a preview. The error data includes the option, answers, feedback text, notes, consequences, review revision and a single-use token. The consequences say which step reads the text and each note. The decision stays open. Check the destination, option, input, and consequences before you approve. The assistant repeats the same request with the token only after you agree.

If another reviewer adds a note, ask the assistant to reread the decision and show the updated preview. A different option needs a separate preview. A closed decision needs no further confirmation. Read `run_get` to see what happened. When a receipt exists, ask the assistant to call `run_verify` and report `ok` and any reasons for failure.

[Inspect the MCP tools and confirmation rules](../reference/protocol.md#control-mcp-server-yunta-mcp) · [How Yunta works](../concepts.md)
