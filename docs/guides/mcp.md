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

## Try the retry backoff fix

In a [configured project](configure.md#check-readiness), ask your assistant to inspect the workflow first.

> Use Yunta to list the workflows in this project. Show me the steps in `yunta/fix` and wait for my confirmation.

Check that the workflow and repository match your intent. Then ask the assistant to start the run.

> Use Yunta to start `yunta/fix` with the request “Cap webhook retry backoff at 30 seconds without altering early attempts.” Give me the run ID.

## Review the same run

Ask the assistant for the status of that run, or open it in the [web app](web.md) with `yunta open <run-id>`. Use the same server and project. Check the destination in `run_get`. Inspect the diff, checks, and any quoted operation inputs before you choose a route. If `can_resolve` is false, ask an authorized approver to review the decision.

## Review a failure with your assistant

For local practice, run `yunta practice --failure` from a terminal and approve the proposed setup. Start the assistant from the example directory and give it the run ID.

> Read this run using `run_get`. Show me the failed step, how many times it ran and its last exit status. Use `decision_get` to inspect the open decision. Preview retry and wait for my answer.

The practice check exits with status 7 twice. A successful tool call means the assistant can read the result. The run still needs a decision. Retry uses the same commit. If the check needs a new commit, stop this attempt and [start a corrected run](../tutorial.md).

For a workspace correction, ask the assistant to read the stopped run with `run_get`. Use the same workflow, project, and workspace for `run_preflight` and `run_start`. Pass the stopped run ID as `corrects` only to `run_start`. Omit `work_item` so Yunta assigns a new one.

The first `decision_resolve` call omits `confirmation_token`. Its `-32002` response contains the consequences, review revision and a single-use token. Check the destination, option, input, and consequences before you approve. The assistant repeats the same request with the token only after you agree.

If another reviewer adds a note, ask the assistant to reread the decision and show the updated preview. A different option needs a separate preview. A closed decision needs no further confirmation. Read `run_get` to see what happened. When a receipt exists, ask the assistant to call `run_verify` and report `ok` and any reasons for failure.

[Inspect the MCP tools and confirmation rules](../reference/protocol.md#control-mcp-server-yunta-mcp) · [How Yunta works](../concepts.md)
