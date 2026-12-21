# Give agents the right knowledge

A ticket tells the agent what someone wants today. A project rule explains what the team expects every time. Keep retry and backoff standards in one place, make them available to the right projects, and prove critical bounds with a test.

## Choose where the context comes from

| What you have | How Yunta can use it | Example |
| --- | --- | --- |
| A request or review note | The [bridge](bridges.md) or client supplies it to this run. | “Webhook retries overflow past attempt 10 and must cap at 30 seconds.” |
| A workflow prompt or upstream output | A step reads the instructions and the context the workflow declares. | A plan, a proof specification, or findings from review |
| Local documents | A registered directory supplies text and Markdown. | A team's working playbook |
| A Git source | A mirror supplies documents at a pinned commit. | Shared reliability rules across services |
| A remote search service | A broker retrieves authorized snippets on demand over HTTPS. | A large internal service catalog |

A request, a comment and a model response stay part of their run unless someone deliberately turns them into reusable guidance. [Learning proposals](learning.md) give the team a review point for that decision.

## Check what a run can use

Start with **Knowledge → Sources** or inspect the daemon directly.

```sh
yunta knowledge sources --json
yunta knowledge resolve --project default --json
```

If the source list is empty, the daemon has no registered sources to search. You can still put project instructions in a workflow prompt and enforce a [delivery check](writing-workflows.md). Adding files to a directory or declaring an ID in project YAML alone does not mount a source.

For an integration, the [knowledge registry](../../crates/engine/src/knowledge.rs) registers organization and project sources. The [registration example](../../crates/server/tests/knowledge_and_naming_contract.rs) shows the source ID, location, Git ref, precedence, mode and access rules. The [RAG broker](../../crates/engine/src/rag.rs) registers external search endpoints separately. The standard CLI inspects and refreshes existing registrations. It has no source creation command. Project YAML rejects `kind: local`.

### Follow one document

Suppose the daemon lists a Git source called `platform` with a file called `rules/webhooks.md`. Substitute your own source ID, project, and path. Ask an administrator to sync the mirror if you lack permission.

```sh
yunta knowledge sync
yunta knowledge search "retry backoff" --source platform --project default
yunta knowledge get platform rules/webhooks.md --project default --start 1 --max-lines 40
yunta knowledge resolve --project default --budget 24576 --json
```

Search finds authorized matches. **Resolve** previews the compiled bundle, its on-demand index and Git pins. A search hit can stay on demand. Check the resolved content before assuming a rule appears in the initial context.

## How selection works

**Source → Access check → Relevance → Context budget → Session**

1. The registry combines project and organization sources. A project cannot reuse an organization ID or claim its reserved precedence.
2. Folder metadata in `_index.yaml` flows down to documents. Front matter can narrow access. The compiler checks the project, groups and visibility before it evaluates `applies_when`.
3. The [compiler](../../crates/domain/src/knowledge.rs) orders eligible documents by descending precedence, then source ID and path. A required document that exceeds the budget produces a resolution error. Optional overflow goes to the on-demand index.
4. An agent session can receive compiled read-only guidance and use `search_knowledge` and `read_knowledge` when those tools are available. Session access can differ from your own. A receipt's `knowledge_pins` identifies Git revisions. A pin alone does not prove the agent reads a particular sentence.

## Search a remote knowledge base

Retrieval-augmented generation (RAG) lets an agent ask for a small piece of a larger collection. The control plane handles HTTPS search or an MCP search tool. The service credential stays with the broker.

Access depends on source policy, verified identity, network permissions and the step's `knowledge_rag` selection. A session with `network: none` cannot call remote search. An external untrusted source needs explicit permission on an editing step. The broker redacts outgoing queries, limits results and marks untrusted text.

A successful query stores its result for the same run, node visit, source and query. Resume can reuse those chunks if the upstream service is offline. An error or timeout leaves the lookup eligible for another attempt.

## Update guidance and check the result

For the webhook retry example, document the 30-second cap and overflow guard in the team's shared source. Review the change, sync the Git mirror, resolve it for the target project, and inspect `knowledge_pins` on a new run. Older receipts retain their recorded pins.

[Improve a rule from repeated work](learning.md) · [Control project access](organizations.md) · [Inspect provider sessions](../explanation/security-and-sessions.md)
