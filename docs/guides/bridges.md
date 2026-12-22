# Start a workflow from GitHub, Jira or Slack

A **bridge** is an optional connection between Yunta and a tool your team uses. It lets you start a workflow from a bug report or a Slack command and receive updates in the same conversation. You can [start directly in Yunta](../index.md#clients-and-integrations) without setting up a bridge.

![GitHub, Jira, and Slack send a request and identity through a bridge. Yunta routes work and returns updates to the source.](../assets/bridge.svg)

## Try it on an issue

Assume the team connects the project, installs the starter pack, and authorizes your account. GitHub issue `#42` is titled “Webhook retries overflow and stall past attempt 10.” Its body includes reproduction details.

1. Comment `/yunta run yunta/fix` on the issue—you do not need to repeat the description.
2. The bridge submits the title, body, labels, issue identity, and reply destination. Yunta verifies source, actor, and project policy (untrusted external reports can pause for human approval before any agent starts).
3. When a decision arrives, open the review link to inspect the diff. If delegated actions are enabled, you can resolve offered options directly from the issue—for example, `/yunta decide revise Cap delay at 30 seconds and test attempt 64`.
4. The linked run preserves one unified history, returning updates and receipts to the issue even when a teammate reviews in the [browser](web.md).

## What travels with a request?

| Start here | Example | Context the bridge sends |
| --- | --- | --- |
| GitHub issue | `/yunta run yunta/fix` | Repository, issue number, title, body, issue type, labels, and reply destination. |
| Jira ticket | `/yunta run yunta/fix` | Site, issue key, summary, description, issue type, labels, and reply destination. |
| Slack channel | `/yunta run yunta/fix Cap webhook retry backoff at 30s` | Brief from the slash command plus channel and thread reply target. |

On GitHub and Jira, an explicit prompt **replaces** the body or description for this request. Omit it to reuse the original. The default workflow request combines title and body. Labels can guide routing. The bridges do not copy the entire comment history.

In Slack, put the essential request in the slash command. Yunta does not fetch the channel backlog. An authorized reply in the linked thread can steer a live session. Channel-level slash commands target the latest active run in that channel or an explicit `--run <id>` reference. Use a decision card button, a thread message shortcut, or the slash command's confirmation dialog for a decision. A plain thread message cannot approve a change.

## Continue a run

- Add a live instruction with `/yunta say Keep the existing currency rounding`. If several sessions are active, identify one with `--session`.
- Use `/yunta note <address> <text>` for a review note. A note stays attached to the selected passage. If several decisions are open, use `--decision` with the ID the bridge lists.
- Read the available options before using `/yunta decide <option>`. The same workflow checks apply to every client. A bridge cannot accept a change while the engine offers only retry and stop. A bridge's answer to a decision, the Slack modal's included, does not say what a `rebind` or a `grant` applied; read it in the run's events (`yunta events <run-id>`) or on a screen.
- Raise a cap with `/yunta grant <amount> [--cap <cap>] [--node <path>]`, in the notation `yunta grant` takes. In Slack, the slash command's reply says what the engine granted, such as `granted the run 5 more node visits`.

## Connect a bridge to a team server

Run the bridge as a separate process. It needs a reachable [server](server.md), a `bridge_relay` service token, credentials for the host platform and a route to a project with the chosen workflow. The commands below bind a local listener. Expose its callback paths through your HTTPS ingress and probe `GET /healthz` before sending an event.

On the server, an administrator can create a scoped token for the relay. Store the result securely as `YUNTA_TOKEN` in the bridge environment. Use a separate token for each bridge and substitute the registered project ID for `default`.

```sh
yunta token create issue-bridge --role bridge_relay --project default
```

The default bridge workflow is `yunta/bugfix-repro`. [Install its pack](writing-packs.md) or choose an installed workflow with `--workflow`. The examples below use the starter fix. Check `--project` if the repository uses a different project ID.

The relay identifies the service. Human actions also need a verified mapping to the person. With trusted identity mapping, the daemon checks delegated actions for replay and enforces approval policy. Configure `--public-url` to attach bookmarkable `/runs/<run>/decisions/<decision>` review links authenticated through browser OIDC login, so teammates inspect and resolve the gate with their own permissions.

[GitHub setup](#connect-github) · [Jira setup](#connect-jira) · [Slack setup](#connect-slack) · [Trust and deduplication](ingestion-and-adoption.md)

## Connect GitHub

Send issue and issue-comment webhooks to `POST /webhook`. The listener verifies `X-Hub-Signature-256`, tracks delivery IDs and ignores bot or marked replies. Enable the issue label trigger if you want to start from a label. Pull request reviews can request a forge sync.

Post `/yunta note <anchor> <text>` on one line in its own comment. If the comment spans multiple lines, the bridge leaves the original text in GitHub and replies **Note not added**. To keep the line breaks, copy the note into **Add note** in the linked review. To try again in GitHub, post a new single-line comment. Edits to an existing comment do not trigger another attempt.

On the pull request, compare the commit in **Yunta verification** with the head you intend to review. A pending result means the run has no current verdict for that commit. A reviewer’s approval does not count as a check. If a command fails, inspect the step, attempt and available exit code. Open the decision to see the evidence and current choices. A mapped reviewer with permission can also use the decision ID in the suggested reply. Open the receipt link after the run finishes to check what it delivers.

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge github \
  --workflow yunta/fix \
  --public-url https://yunta.example \
  --listen 127.0.0.1:8781 \
  --webhook-secret "$YUNTA_GITHUB_WEBHOOK_SECRET" \
  --repo owner/repo \
  --github-token "$GITHUB_TOKEN"
```

## Connect Jira

Send Jira issue and comment events to `POST /webhook`. Use a shared webhook secret or the supported Connect JWT verification. Configure the organization groups that can supply trusted content. The bridge can post formatted comments, PR links and configured issue transitions.

Follow the issue comment to the open decision, stopped run or final receipt. If Jira denies a transition, the comment stays on the issue. Check the bridge log for the issue key and transition ID, confirm which transitions the service account can perform from the current status and move the issue manually if needed. Replaying a recorded comment leaves the issue status alone.

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge jira \
  --workflow yunta/fix \
  --public-url https://yunta.example \
  --listen 127.0.0.1:8782 \
  --webhook-secret "$YUNTA_JIRA_WEBHOOK_SECRET" \
  --jira-url https://acme.atlassian.net \
  --jira-email bot@acme.example \
  --jira-api-token "$YUNTA_JIRA_API_TOKEN" \
  --allowed-org-group engineering
```

## Connect Slack

Configure the slash command at `/slack/commands`, event subscriptions at `/slack/events` and interactions at `/slack/interactions`. The receiver checks Slack signatures and timestamps. Configure allowed users before treating commands as internal. Give the bot access to the channel where it posts decisions.

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge slack \
  --workflow yunta/fix \
  --listen 127.0.0.1:8783 \
  --signing-secret "$YUNTA_SLACK_SIGNING_SECRET" \
  --bot-token "$YUNTA_SLACK_BOT_TOKEN" \
  --allowed-user U0123456789 \
  --channel C0123456789
```

A failure card shows the step and the last available attempt for that step. Open the review to check the current choices. If another person acts first, the thread shows the recorded decision. Check the receipt separately to see what the run verifies. If Slack cannot acknowledge a post, check the thread before sending it again.

## Check the round trip

Use a test issue on a connected project, inspect the run ID and wait for a decision. If it never appears, check webhook delivery and signatures, then inspect routing and trust. If a comment fails to resolve a decision, check the actor mapping, decision ID and allowed choices. A repeated delivery can refer to an existing run.

For a custom consumer, read public events with a named cursor. Acknowledge only the last position your consumer processes successfully. Replace `42` with that position.

```sh
yunta events --public --reader github-bridge
yunta events ack github-bridge 42
```

For push delivery, use `yunta webhook set <name> <url> <secret>`. Verify the HMAC-SHA256 signature over `{timestamp_ms}.{body}`. Check `/healthz` and `/metrics` for exhausted deliveries.

[Route a custom work item](ingestion-and-adoption.md) · [Follow a run through the protocol](../reference/protocol.md)
