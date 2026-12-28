# How Yunta works

When a single prompt asks a coding agent to analyze a bug, edit code, run tests, and open a pull request, every obligation relies on the model following prose instructions. A claim like “all tests pass” gives a reviewer no guarantee that the right test ran or stayed untouched.

Yunta moves those obligations out of the prompt and into a checked **workflow** stored in Git. Each agent sees only its assigned phase and allowed files. The engine enforces order, confinement, external checks, and human decisions.

![A workflow in Git lets only changes to src/** pass, runs invariant tests outside the agent, and routes passing diffs to review or failures to recovery.](assets/flow.svg)

## What stays predictable across models

A **node** is a unit of work (an agent session, a shell command, a sub-workflow call, or a pull request). A **gate** is a human or policy decision with named options. A **run** is one execution of a workflow against a specific request and Git base commit.

| The team declares | The engine enforces | What can vary |
| --- | --- | --- |
| Phase order (`after`, `when`) | Downstream nodes wait for prerequisites and truthy predicates | Active branches follow evidence and gate choices |
| Write boundaries (`permissions`, `scope`) | The OS sandbox keeps writes in the worktree of the run, and a step passes only when all its changes are in its `scope` | The agent chooses the implementation inside that scope |
| Proof obligations (`invariant`, `criteria`) | The engine runs checks outside the editing session | Test outcomes and diffs differ per attempt |
| Human checkpoints (`kind: gate`, `ask: always`) | Execution pauses until an authorized actor resolves an offered option | Reviewers accept, attach line notes, or route work back |

## Phase permissions: why tests stay trustworthy

Multi-phase workflows separate **who analyzes**, **who writes proof**, **who edits production code**, and **who reviews**:

1. **Analyze (`permissions: read`, `network: none`):** inspect the repository and emit a structured plan or diagnosis without changing files.
2. **Prove (`scope: ["tests/**"]` or protected project tests):** establish a test that fails on the base commit before implementation starts.
3. **Implement (`scope: ["src/**"]`):** edit source files inside an OS sandbox (`sandbox-exec` on macOS, `bubblewrap` on Linux) with an allowlisted egress proxy. A change outside `src/**` does not pass, and the [protected paths](explanation/security-and-sessions.md#who-holds-what-a-step-may-write) (`.git`, `.yunta/`, and the tests you name in `judges`) are read-only.
4. **Judge (`invariant: true`):** run the project test command independently against the full candidate tree before any human sees a shipping decision.
5. **Review (`kind: gate`, `shows: [changes]`):** inspect the diff, attach line notes, and either accept or route back to `fix` with a bounded `max` retry count.

## Deterministic replay and receipts

Every transition appends a typed record to the run's **event log** (`node_started`, `delivery_judged`, `decision_opened`, `decision_resolved`, and more).

- **Replay never re-calls a model or re-runs a shell command.** Folding the recorded event log deterministically reconstructs the exact run state, open gates, and next executable steps.
- **Crashes and restarts preserve progress.** Rebuilding derived SQLite or PostgreSQL projections (`yunta doctor --rebuild`) yields the identical `RunView`, open decisions, and receipt digest.
- **Receipts are independently verifiable.** Running `yunta verify <run-id> --json` checks the integrity of the recorded evidence without executing project code.

## One daemon across every surface

![Yunta clients, MCP clients, and optional bridges communicate over JSON-RPC 2.0 with one daemon that coordinates execution, evidence, and the forge.](assets/architecture.svg)

Business logic lives once in the daemon. You can [start a fix from Codex via MCP](guides/mcp.md), read the diff and answer in the [web app](guides/web.md), and verify the receipt from the CLI with `yunta verify <run-id>`. All surfaces share one [JSON-RPC 2.0 protocol](reference/protocol.md), one authentication boundary, and one event history.

Every client shows a run as one **thread**: your request, each step with what its agent said, your answers, and the outcome. The [side chat](guides/web.md#ask-about-a-run) stands beside the thread. It answers questions about the run, and nothing said there enters the run or reaches its agents.

A solo developer runs a local daemon on demand. A [team server](guides/server.md) adds TLS, OIDC login, RBAC tokens, and [organization policy](guides/organizations.md). Standalone [workers](guides/cluster-and-initiatives.md) spread confined execution across hosts.

## Continuous improvement with human sign-off

After delivery, teams can compare review notes and merge-queue repairs against prior runs. When the same failure pattern repeats, a [learning check](guides/learning.md) can open a draft pull request. A person verifies the root cause and decides whether it belongs in [knowledge sources](guides/knowledge-sources.md), a workflow prompt, or an invariant test.

[Follow the multi-phase walkthrough](example.md) · [Run the 5-minute quickstart](tutorial.md)
