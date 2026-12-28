# Capabilities and scope

Choose a starting point based on the work you want to hand over. Each row names the setup or human decision that still belongs to your team.

| Start with | What Yunta does | What you provide |
| --- | --- | --- |
| A [local check](tutorial.md) | Runs a command, waits for your decision and records a receipt | A Git repository, a shell and a meaningful check |
| An [agent task](guides/configure.md) | Limits the edit scope, invokes the runner and judges the declared criteria | An authenticated provider, allowed tools and tests that cover the requirement |
| A [pull request](gallery.md) | Follows the workflow's route to review and publication | A forge connection, permissions and the approval policy |
| An [issue or conversation](guides/bridges.md) | Carries the request to a project and routes updates back | An installed bridge, linked accounts and rules for where work goes |
| A [team playbook](guides/knowledge-sources.md) | Resolves permitted guidance and records Git pins | Registered sources and access rules |
| A [recurring problem](guides/learning.md) | Groups outcome signals and can propose a change | A person to verify the cause, refine the draft and check later results |
| A [queue](guides/environments-and-merge-queue.md) | Checks a PR against its integration baseline and can route a repair | A protected branch, required checks and review of code repairs |
| A [rollout across repositories](guides/cluster-and-initiatives.md) | Coordinates dependent work and tracks outcomes | Project registrations, dependency order and deployment reports |

## Choose how to operate it

- **One developer.** Run a local daemon. Switch between the [command line](tutorial.md), [terminal UI](guides/tui.md), [web app](guides/web.md), [desktop app](guides/desktop.md) and [MCP clients](guides/mcp.md).
- **One team.** Add [authenticated access](guides/server.md), [policy](guides/organizations.md) and [safe ingestion](guides/ingestion-and-adoption.md). Try one low-risk workflow before increasing its adoption level.
- **Multiple hosts.** Plan [storage and metrics](guides/metrics-rag-and-learning.md), [worker leases](guides/cluster-and-initiatives.md) and [recovery](guides/recovery.md) together.

## Boundaries to plan for

The engine makes the workflow repeatable. A new model call may produce a different change, an unavailable external service can stop a run, and a missing test can leave a defect undetected. Review the [security model](../SECURITY.md), [compatibility guarantees](compatibility.md) and [release history](../CHANGELOG.md) before a rollout.
