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

Ask the assistant for the status of that run, or open it in the [web app](web.md) with `yunta open <run-id>`. Use the same server and project. When a decision is ready, inspect the diff and the checks before you choose a route.

[Inspect the MCP tools and confirmation rules](../reference/protocol.md#control-mcp-server-yunta-mcp) · [How Yunta works](../concepts.md)
