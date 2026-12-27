# Start a workflow from GitHub, Jira or Slack

A **bridge** is an optional connection between Yunta and a tool your team uses. It lets you start a workflow from a bug report or a Slack command and receive updates in the same conversation. You can [start directly in Yunta](../index.md#clients-and-integrations) without setting up a bridge.

![GitHub, Jira, and Slack send a request and identity through a bridge. Yunta routes work and returns updates to the source.](../assets/bridge.svg)

## Try it on an issue

Assume the team connects the project, installs the starter pack, and authorizes your account. GitHub issue `#42` is titled “Webhook retries overflow and stall past attempt 10.” Its body includes reproduction details.

1. Comment `/yunta run yunta/fix` on the issue—you do not need to repeat the description.
2. The bridge submits the title, body, labels, issue identity, and reply destination. Yunta verifies source, actor, and project policy (untrusted external reports can pause for human approval before any agent starts).
3. If the server manages workspaces, open **Inbox** in [Yunta](web.md) to review decisions or stopped runs. The relay keeps run details and receipts out of public comments.
4. On a server without workspaces, open the review link in the issue. If delegated actions are enabled, you can reply with `/yunta decide revise Cap delay at 30 seconds and test attempt 64`.
5. Open the run to verify its receipt. Check that the verdict covers the commit you intend to ship.

## Check an unconfirmed request

If the channel gives no confirmation, check **Delivery → Work items → History** before repeating a workspace request. The history links the request to its runs and receipts. You can also use `yunta work show <work-id>`. If a run follows another one, its history names that run.

In Slack, use `/yunta status <work-id>` in the original channel. The private reply points you to **Inbox** for a stopped run or to the request history if you cannot inspect the run. A timeout can leave the result unknown. Check whether Yunta already lists the request before you send it again.

On a server without workspaces, check **Runs**. If a comment or transition fails, open the run to see which action Yunta records.

## What travels with a request?

| Start here | Example | Context the bridge sends |
| --- | --- | --- |
| GitHub issue | `/yunta run yunta/fix` | Repository, issue number, title, body, issue type, labels, and reply destination. |
| Jira ticket | `/yunta run yunta/fix` | Site, issue key, summary, description, issue type, labels, and reply destination. |
| Slack channel | `/yunta run yunta/fix Cap webhook retry backoff at 30s` | Brief from the command, Slack team, channel, user and delivery identifier. |

On GitHub and Jira, an explicit prompt **replaces** the body or description for this request. Omit it to reuse the original. The default workflow request combines title and body. Labels can guide routing. The bridges do not copy the entire comment history.

In Slack, put the essential request in the slash command. Yunta does not fetch the channel backlog.

## Ask for work in several apps

One ticket can need work in several projects. Each project gets a run of its own, with its own folder, branch and pull request, and no run waits for another.

- **By hand.** Send one command for each project, such as `/yunta run yunta/fix --project shop` and then `/yunta run yunta/fix --project mobile`. Words you add take the place of the ticket's description in that run only, as in `/yunta run yunta/fix --project mobile Keep the cart when the app closes`.
- **With a rule for each app.** On a server with workspaces, every [automation](#route-work-with-workspace-automations) that matches a GitHub or Jira ticket starts its own run. On a server without them, the first rule that matches decides, unless it says [`continue: true`](ingestion-and-adoption.md#send-one-ticket-to-several-projects).
- **Later on.** Add the label of the second app once you know that it needs work too. Only the rules that the new label brings in start a run, so the work the first app finished is not done again. On a server without workspaces, the rule of the first app needs `continue: true` here too.

`--project` and `--workspace` can stand anywhere in the command. Put them in quotes, or write `--` before them, when they are part of your words.

A request that repeats the ticket, the project, the workspace, the workflow and the words of a run that is not over joins that run. On a server without workspaces, an answer then says which run does the work and how to close it if you want to start again. It also gives the reason of each project that could not start, with the command that asks for the same work in that project alone. When the reason is Yunta itself, send that command if nothing starts in a few minutes. On GitHub and Jira the answer is a comment, and in Slack only you see it.

On a server without workspaces, only people the bridge or the server knows can name a project. Nothing starts when somebody else does, and the ticket says nothing about it.

- On GitHub they are the owner of the repository and the members of its organization. GitHub may not say so about a member who keeps that private.
- On Jira they are the people in an allowed group, or every Atlassian account when you set no group.
- In Slack they are the allowed users.
- On any of them, it is enough that the server has the account [mapped to an identity](#connect-a-bridge-to-a-team-server).

Anybody else can name a workflow where no rule decides it. A ticket gets one run for all the workflows they name, besides the run of the configured one.

On a server with workspaces, your access to the project decides.

## Choose a project from Slack

In a channel connected to a Yunta workspace, replies are visible only to you. The Slack team and channel identify the workspace. Your access and the installed workflow determine which projects you can choose.

1. Send `/yunta run yunta/fix Cap webhook retry backoff at 30s`. To name a destination, use `/yunta run yunta/fix --workspace store --project checkout Cap webhook retry backoff at 30s`.
2. You can also mention `@yunta` in a bound channel—for example, `@yunta Cap webhook retry backoff at 30s`, `@yunta workflows`, `@yunta diagnose webhook retries stall`, or `@yunta status` inside an existing thread. The bridge forwards the signed Slack context to the server and replies privately so decisions and project names stay out of public channel messages.
3. If several projects qualify, use the work ID in the reply and choose one with `/yunta select <work-id> checkout`. A project name in the request can prompt a suggestion. You still choose the project. A missing or inaccessible destination stops the request.
4. Check the workspace, project, workflow and write scope in the private reply. Use `/yunta start <work-id>` to start the run.
5. Check progress with `/yunta status <work-id>`, `@yunta status` in the originating thread, or `/yunta --run <run-id> status` in the same channel. When Slack supplies a thread, status lookup resolves your persisted request privately across restarts, including after you continue the request into an initiative. Supply its ID if the thread contains several requests.

To inspect workflows you can run in a workspace or ask for a read-only routing suggestion before submitting work, use the CLI or Slack commands:

```sh
yunta workspace workflows store
yunta work diagnose store "Webhook retries stall in checkout"
```

In Slack, `/yunta workflows` and `/yunta diagnose <request>` return the same caller-filtered results privately. Diagnosis is read-only and never starts a run, creates a work item, or requests approval on its own—you still review and confirm any destination explicitly.

- **Deterministic by default:** Ranks suggestions locally using only workspace metadata your account can access (authorized projects, installed workflows, matching automation rules, bounded `README.md` headings respecting `permissions_paths_deny`, and workspace knowledge IDs).
- **Explicit model opt-in:** Model-assisted ranking requires both `YUNTA_DIAGNOSIS_MODEL` on the server and an enabled [model gateway](organizations.md#key-through-gateway-and-jwks) configured for Anthropic Messages (policy provider `claude`) or OpenAI Responses or Chat Completions (policy provider `codex`).
- **Policy limits and fallback:** Enforces the active signed organization policy (valid bundle, `providers_allow`, `models_allow`, `network_ceiling`, and `network_hosts_deny`), redacts and bounds outbound candidate metadata, and rechecks live grants and workflows before replying. Diagnosis falls back deterministically whenever opt-in is absent, the gateway path is unsupported, spend or per-run token ceilings are configured, or the upstream is unavailable.

## Route work with workspace automations

Unscoped server administrators and owners of the workspace's organization can define optional `automations` rules on a [workspace](workspace-and-knowledge.md) to map `slack`, `github`, and `jira` triggers to a member project and an installed workflow:

```json
{
  "id": "gh-checkout-bugs",
  "source": "github",
  "pattern": "*retry*",
  "project": "checkout",
  "workflow": "yunta/fix",
  "enabled": true,
  "conditions": {
    "repository": "acme/checkout",
    "labels": ["bug"],
    "issue_type": "Issue"
  }
}
```

Optional `conditions` narrow when a rule matches:

- `slack`: a `channel_id` bound to the workspace.
- `github`: `repository` (`owner/repo`), required `labels`, and `issue_type`.
- `jira`: `issue_key_prefix`, `site_id`, required `labels`, and `issue_type`.

The bridge forwards the signed origin and issue context while the server evaluates rules centrally:

- An explicit permitted destination always takes priority over automation rules.
- A denied explicit destination or a rule matching an unauthorized project fails closed and never redirects to another project or reveals private repositories.
- Every rule that matches a GitHub or Jira ticket starts a run of its own, in its workspace, its project and with its workflow. Two rules that lead to the same place start one run. A rule that cannot start, for example because its workflow is not installed, does not stop the others. A Slack request that matches several rules asks you to choose a project.
- Only unscoped server administrators and owners of the workspace's organization can view and edit `automations`. Delegated workspace administrators cannot see or change them (see [authority boundaries](organizations.md#authority-boundaries)).
- Matched issue automations run through the same actor identity mapping, preflight checks, untrusted-content approval gate, deduplication, and idempotency checks as direct ingestion, recording the matched rule, workspace, and source in the run's immutable inputs.

Because omitting `--project`, `--workflow`, or `--trigger-label` uses bridge defaults (`default`, `yunta/bugfix-repro`, and `ai-ready`), pass explicit empty values when using centralized workspace automations—and omit `--trigger-status` on Jira. Set each bridge's webhook secret and optional platform configuration through environment variables (`YUNTA_GITHUB_WEBHOOK_SECRET`, `YUNTA_GITHUB_REPO`, `GITHUB_TOKEN`; or `YUNTA_JIRA_WEBHOOK_SECRET`, `YUNTA_JIRA_URL`, `YUNTA_JIRA_EMAIL`, `YUNTA_JIRA_API_TOKEN`) or pass the corresponding flags shown below:

```sh
# GitHub
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge github \
  --project "" --workflow "" --trigger-label ""

# Jira (omit --trigger-status)
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge jira \
  --project "" --workflow "" --trigger-label ""
```

Use an unscoped `bridge_relay` token (omit `--project` on `yunta token create`) when one bridge routes across multiple projects.

For work another team owns, ask for an operation they publish to your workspace, such as `/yunta request reconcile --input order-id="ORD 42" Check the totals for order 42`. Repeat `--input KEY=VALUE` for each declared input and quote values that contain spaces or `=`. Slack replies never echo raw input values; the owning team reviews the request and its inputs in Yunta. You can track the request with its work ID without access to their project.

If your own workflow depends on that operation, use `/yunta run yunta/fix --project checkout --operation reconcile --input order-id="ORD 42" Check order 42`. Pass `--input` only when targeting an operation. When the owning team's run finishes, check the request status and confirm your own run with `/yunta start <work-id>`.

Open Yunta for live instructions and decisions. The bridge skips public updates, message shortcuts and thread replies while the server manages workspaces.

On a server without workspace configuration, the bridge starts runs directly. Each run has a message of its own, and an authorized reply in its thread can steer a live session. A command in the channel goes to [the run it fits](#continue-a-run) among those that started there, or to the one you name with `--run <id>`. Use a decision card, a thread message shortcut or the confirmation dialog for decisions.

## Continue a run

Check the run revision on a decision notification and open the linked review for the latest evidence. Review open findings before choosing an option. When a step fails, retry repeats that step on the same base. Stop preserves the run history.

- When a ticket or a Slack channel has several runs, the bridge looks for the one your command is about. `/yunta resume` goes to the stopped run, and `/yunta decide <option>` to the one that waits for a decision. When more than one could take it, none of them gets it. The answer lists each run with its project, and your command ready to copy with `--run <id>` in it. Only somebody who can act on a run gets that answer, and in Slack nobody else sees it. `/yunta say` always asks while two runs are not over, because an agent would act on words meant for another one.
- Add a live instruction with `/yunta say Keep the existing currency rounding`. If several sessions are active, identify one with `--session`.
- Use `/yunta note <address> <text>` for a review note. A note stays attached to the selected passage. If several decisions are open, use `--decision` with the ID the bridge lists.
- Read the available options before using `/yunta decide <option>`. The same workflow checks apply to every client. A bridge cannot accept a change while the engine offers only retry and stop.
- Go on with a stopped run with `/yunta resume`, and with a failed step with `/yunta decide retry`. Add `--model codex/gpt-6.3-astra:high` to either for another model, written [as in the shell](../reference/cli-and-config.md#pick-the-models-of-one-run). `resume` also takes `--runner <name>` for another configured runner. With a model that cannot be used, nothing changes and the bridge tells you why.
- Raise a cap with `/yunta grant <amount> [--cap <cap>] [--node <path>]`, in the notation `yunta grant` takes.

After a decision, a resume or a grant, the bridge says what the engine applied, such as `Granted the run 5 more visits` or the model the run goes on with, and warns you as a start would. It says so without waiting for the run.

When a command is refused, the bridge names the command and says why, in the words the shell prints:

```text
invalid [unknown_provider]: /yunta decide retry --model acme/haiku
fix: There is no provider 'acme'. Use one of: claude, codex, antigravity.
```

Either answer comes where you wrote the command:

- In Slack you read it in the reply to the slash command, in the dialog after you confirm a decision, or in a private message in the run's thread.
- On GitHub and Jira you read it in one comment on the issue or pull request.

An accepted command that changes none of that, such as a note, gets no message.

A folder of the server reads `[REDACTED]` in the answer, because people from outside can see a ticket.

The bridge answers a command once, also when the service delivers it again. To try again, write the command again. A person Yunta does not know, or who may not give that command, gets no answer. For `/yunta run` on a server without workspaces, it is enough that [the bridge knows them](#ask-for-work-in-several-apps). In Slack, whoever may not start work in a project reads **This request is unavailable here**, which does not say whether that project exists. A command that Yunta fails to handle gets no answer either: the webhook gets an error status, so the service can deliver it again.

## Connect a bridge to a team server

Run the bridge as a separate process. It needs a reachable [server](server.md), a `bridge_relay` service token, credentials for the host platform and a route to a project with the chosen workflow. The commands below bind a local listener. Expose its callback paths through your HTTPS ingress and probe `GET /healthz` before sending an event.

On the server, an administrator can create a scoped token for the relay. Store the result securely as `YUNTA_TOKEN` in the bridge environment. Use a separate token for each bridge, substitute the registered project ID for `default`, or omit `--project` when routing across multiple projects with workspace automations.

```sh
yunta token create issue-bridge --role bridge_relay --project default
```

The default bridge workflow is `yunta/bugfix-repro`. [Install its pack](writing-packs.md) or choose an installed workflow with `--workflow`. The examples below use the starter fix. Check `--project` if the repository uses a different project ID.

The relay identifies the service. Human actions also need a verified mapping to the person. With trusted identity mapping, the daemon checks delegated actions for replay and enforces approval policy. Configure `--public-url` to attach bookmarkable `/runs/<run>/decisions/<decision>` review links authenticated through browser OIDC login, so teammates inspect and resolve the gate with their own permissions.

[GitHub setup](#connect-github) · [Jira setup](#connect-jira) · [Slack setup](#connect-slack) · [Trust and deduplication](ingestion-and-adoption.md)

## Connect GitHub

Send issue and issue-comment webhooks to `POST /webhook`. The listener verifies `X-Hub-Signature-256`, tracks delivery IDs and ignores bot or marked replies. A command counts once when the webhook of the repository and the one of its organization both bring its comment. Enable the issue label trigger if you want to start from a label. A label added later starts only the work it asks for, not the work the ticket asked for before. Pull request reviews can request a forge sync.

A bridge speaks in the repository you give it with `--repo`. When the run of an issue opens its pull request in another repository, the issue gets the link and goes on hearing from the run. To hear from it on the pull request too, start a bridge for that repository, with a `--reader` name of its own.

Post `/yunta note <anchor> <text>` on one line in its own comment. If the comment spans multiple lines, the bridge leaves the original text in GitHub and replies **Note not added**. To keep the line breaks, copy the note into **Add note** in the linked review. To try again in GitHub, post a new single-line comment. Edits to an existing comment do not trigger another attempt.

For direct runs, each review summarizes the open findings, the note count and the effect of each available option. Check the required answers in Yunta. A comment can name a choice but cannot supply structured answers. Use the decision ID in the note command so your feedback reaches the intended review.

If the bridge posts a pull request update, compare the commit in **Yunta verification** with the head you intend to review. A pending result means the run has no current verdict for that commit. A reviewer’s approval does not count as a check. If a command fails, inspect the step, attempt and available exit code. Open the decision to see the evidence and current choices. A mapped reviewer with permission can also use the decision ID in the suggested reply. Open the receipt link after the run finishes to check what it delivers.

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

For a direct run, the ticket shows the review separately from the transition. Read **What happens next** to distinguish another planning round from implementation. If the review requires answers, open the linked decision in Yunta. The issue comment omits note text and submitted operation inputs.

A change to a ticket starts only the work it brings, such as that of a label you add. A ticket with several runs moves to Done when the last one is over, as long as one of them finished. Until then, the comment of a finished run says which ones are still going. If you open a ticket again, start a run and close it, the ticket stays open.

When only some people can read a comment, the answer of the bridge leaves out what the comment said, because everybody who sees the issue can read that answer. It also leaves out why the command is refused and what it changed, since both can repeat its words. Give the command in Yunta to read why, or open the run to read what changed.

If Jira receives a run update, follow the issue comment to the open decision, stopped run, or final receipt. If Jira denies a transition, the comment stays on the issue. Check the bridge log for the issue key and transition ID, confirm which transitions the service account can perform from the current status and move the issue manually if needed. Replaying a recorded comment leaves the issue status alone.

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

Configure the slash command at `/slack/commands`, event subscriptions at `/slack/events` and interactions at `/slack/interactions`. The receiver checks Slack signatures and timestamps. Configure allowed users before treating commands as internal.

For private workspace commands, add the Slack team ID and channel ID to the workspace. Set a channel project if the channel has a default destination. Associate each Slack user ID with a member and grant access to the relevant projects. The bot's default channel and project do not grant access. For direct runs on a server without workspace configuration, give the bot access to the channel where it posts decisions.

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge slack \
  --workflow yunta/fix \
  --listen 127.0.0.1:8783 \
  --signing-secret "$YUNTA_SLACK_SIGNING_SECRET" \
  --bot-token "$YUNTA_SLACK_BOT_TOKEN" \
  --allowed-user U0123456789 \
  --channel C0123456789
```

In a linked thread, the review card summarizes the most serious open finding and where the available choices lead. Required answers move confirmation to Yunta. Use **Open in Yunta** when the public URL is configured, or find the run in **Inbox**. Compare the requested behavior with the proof before approving. A reply or approval alone does not verify an untested condition.

On a server without workspaces, a failure card shows the step and its last available attempt. Open the review to check the current choices. If another person acts first, the thread shows the recorded decision. Check the receipt separately to see what the run verifies. If Slack cannot acknowledge a post, check the thread before sending it again.

## Check the round trip

Use a test issue on a connected project, inspect the run ID and wait for a decision. If it never appears, check webhook delivery and signatures, then inspect routing and trust. If a command changes nothing, read the bridge's answer to it. With no answer, check the actor mapping and what that person may do. A repeated delivery gets the same run, also when that run is over.

When the server cannot take a change of a ticket for the moment, for example because as many runs as it allows are at work, the bridge answers `503` and does not count the delivery as seen. Work that did start is not started twice when the delivery comes again. Jira sends it again by itself, up to five times in about an hour and a half. On GitHub, open the webhook's recent deliveries and choose **Redeliver**. Whoever wrote a command reads in the answer that there is no room, and writes it again later.

For a custom consumer, read public events with a named cursor. Acknowledge only the last position your consumer processes successfully. Replace `42` with that position.

```sh
yunta events --public --reader github-bridge
yunta events ack github-bridge 42
```

For push delivery, use `yunta webhook set <name> <url> <secret>`. Verify the HMAC-SHA256 signature over `{timestamp_ms}.{body}`. Check `/healthz` and `/metrics` for exhausted deliveries.

[Manage organizations and access](organizations.md) · [Route a custom work item](ingestion-and-adoption.md) · [Follow a run through the protocol](../reference/protocol.md)
