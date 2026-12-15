# Why the engine owns the workflow

Suppose a prompt asks an agent to plan a change, wait for approval, edit two files, run tests and open a pull request. Each step depends on the model remembering the instructions and interpreting them correctly. A sentence like “all tests pass” gives the reviewer a claim to investigate.

With Yunta, the team writes those obligations into a **workflow**. The model sees its assigned task. The engine decides which step is ready, runs the checks and exposes only the choices the workflow allows.

![The engine assigns a scoped edit, tests the result and routes failure to recovery or success to review.](assets/flow.svg)

## What stays the same when the model changes?

The repository holds the workflow in YAML. A **node** is a unit of work, such as an edit or a command. A **gate** is a decision with named options. A **run** is one execution of that workflow against a particular request and starting commit.

| The team declares | The engine enforces | What can vary |
| --- | --- | --- |
| Which step depends on which | A step waits for its prerequisites | The route changes with evidence and choices |
| Which files an agent can edit | The session runs with a defined scope | The agent chooses a patch within that scope |
| What proves the change works | The engine evaluates the declared checks | The patch, test results and external systems can differ |
| Where a person must decide | A gate with `ask: always` waits for a choice | The reviewer can accept or request a revision |

A fresh run can produce different code. Given the same checked workflow and recorded history, the engine derives the same state and next steps. **Replay** reads that history. It does not ask a model to recreate its answer or run a test again.

## From conversation to evidence

1. **Choose how to start.** [Start a run directly](index.md#choose-how-to-start) or use an [optional bridge](guides/bridges.md) to bring in a request and a reply destination from an issue, ticket or chat.
2. **Check the definition.** Yunta checks references, routes, types and permissions before launching a model. The daemon manages a Git worktree for the run.
3. **Give the agent context.** The task can include a plan, findings, selected documents and [authorized knowledge](guides/knowledge-sources.md). Filesystem and network access depend on the [session policy](explanation/security-and-sessions.md).
4. **Judge the change.** A step can have its own criteria. A delivery check can also require the combined change to pass before a reviewer sees a shipping decision.
5. **Record the outcome.** The event log keeps decisions and verdicts. A finished run has a receipt you can verify. A pull request requires an explicit delivery step.

## One history across clients

![Clients and bridges connect to one daemon. The daemon connects execution, stored evidence and the forge.](assets/architecture.svg)

The daemon keeps the run. You can [start the shipping fix in Codex](guides/mcp.md), open the diff in the [web app](guides/web.md) and check progress with `yunta status <run-id>`. Each client reads the run history through a [shared protocol](reference/protocol.md). Authentication and permissions still apply when you switch clients.

A workstation can run a local daemon. A [team server](guides/server.md) adds shared access and organization policy. [Workers](guides/cluster-and-initiatives.md) let a team spread execution across hosts.

## What happens after delivery?

Teams can compare later outcomes with the original request. If the same kind of rework keeps appearing, a [learning check](guides/learning.md) can propose a rule for review. A team can turn a useful rule into an instruction for an agent or an executable test for the engine.

[See why a one-character change matters](example.md) · [Build a first workflow](tutorial.md)
