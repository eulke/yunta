# Start a workflow from GitHub, Jira or Slack

A connector lets your team request work from a bug report or a message and follow progress in the same place. [Install it in Settings](#install-a-connector-in-settings) or [run its program, called a bridge, yourself](#install-a-bridge). You can also [write your own bridge](writing-bridges.md) or [start directly in Yunta](../index.md#clients-and-integrations).

![GitHub, Jira, and Slack send a request and identity through a bridge. Yunta routes work and returns updates to the source.](../assets/bridge.svg)

## Try it on an issue

Assume the team connects the project, installs the starter pack, and links your account. GitHub issue `#42` is titled “Webhook retries overflow and stall past attempt 10.” Its body includes reproduction details.

1. Comment `/yunta run yunta/fix` on the issue—you do not need to repeat the description.
2. The bridge sends the title, the body, the labels and who asks. Yunta checks that person and the project's policy. A report from outside can pause for a person's approval before any agent starts.
3. If the server manages workspaces, open **Inbox** in [Yunta](web.md) to review decisions or stopped runs. The bridge keeps run details and receipts out of public comments.
4. On a server without workspaces, open the review link in the issue. If [the policy takes approvals from a bridge](#link-the-accounts-of-people), you can reply with `/yunta decide revise Cap delay at 30 seconds and test attempt 64`.
5. Open the run to verify its receipt. Check that the verdict covers the commit you intend to ship.

## Install a connector in Settings

Open **Settings → Connectors** under **Integrations**. With local Yunta the connector runs on this computer while it stays awake and online. With a server it runs there, even after you close the browser. A server administrator [sets up the host](connector-administration.md) and chooses **Install** once per connector. [Private packages](writing-connectors.md) show the publisher named by your administrator. Check the publisher before entering account details.

1. Choose your organization and open the connector. Choose **Connect another** to add a separate account. Each connection keeps its own credentials, links, access and status. When you use the same GitHub or Slack app, choose its registration to skip entering its keys again.
2. Connect the account using the instructions below. Yunta checks the account and lists the sources it can read. Opening the connection again never displays its saved secrets.
3. Set the account’s **Preferences** if available. Choose **Save changes**. In **Settings → Projects**, open the checkout and choose **Incoming requests** to select the repositories or issue trackers that can send work there. For shared channels, set the audience on the channel in Connectors. A preview starts no work and sends no message. If the organization requires review, a different person approves the connection and its changes before requests start.
4. Open the gear and select **Set up webhooks**. Copy the addresses from **Webhooks** to the provider. For local endpoints, [forward a public HTTPS address](connector-administration.md#prepare-the-host) to the indicated local address. **Webhook verified** means the connector receives a signed request.
5. Choose **Link account** on the connection. Enter the person's external account and Yunta identity. An administrator can review or remove the link in [Linked accounts](#link-the-accounts-of-people). Each person also needs permission to use this connection and run the destination project.

If Yunta cannot access the credential store, unlock the keychain on the computer that runs Yunta. On a server, ask the administrator to check the [organization's store](connector-administration.md#configure-the-store). Choose **Reload settings** to check the connection before entering credentials again.

### GitHub

Install a [GitHub App](https://docs.github.com/en/apps/creating-github-apps/about-creating-github-apps/best-practices-for-creating-a-github-app) on the selected repositories in a user or organization account. Use a user or organization installation. Enterprise-wide installations cannot limit a token to a single repository. Grant read and write access to issues and pull requests. Enter the app ID, select the app's PEM private key and enter its webhook secret and installation ID. Choose **Connect with GitHub**. Yunta requests metadata access for discovery and a separate write token for each linked repository.

The connection lists the repositories the installation can access. **Connected** with zero links means the account is authorized and no project receives requests yet. Search by owner or repository name in a long list. If one is missing, check the installation’s repository access and choose **Refresh repositories**.

Open **Workspaces → Projects** and choose **Project settings** on the project. You can also choose the checkout in **Settings → Projects**. Under **Incoming requests**, choose **Link repositories** next to the account. If no account is available, **Connect an account** opens Connectors for the same owner. After authorization, choose **View projects** and open the checkout.

Search by owner or name and check one or more repositories. The **Git remote** hint puts a matching repository first without selecting it. Selections stay checked across searches. Choose **Show selected** to review them together, then **Save links**. To remove links, choose **Edit links** and clear the corresponding checkboxes. If the project belongs to several workspaces, choose the workspace the link applies to.

Each link lets the project receive requests from that repository. For publication, [choose a provider](../reference/cli-and-config.md#select-a-pull-request-connector) and confirm the project's Git remote and account under **Pull requests**. You can publish and follow changes without accepting any incoming requests. Set up the app webhook once for all linked repositories. Subscribe to the issue and comment events you use.

For [pull request gates](../reference/language.md#follow-a-pull-request), [check the provider in Settings → Delivery](../reference/cli-and-config.md#select-a-pull-request-connector). Grant read access to contents, checks and commit statuses for CI and base comparisons. Publishing a verification check needs write access to checks. Updating a branch or controlling automatic merge and queue membership needs write access to contents and pull requests. Yunta requests only the permissions for the operation on the linked repository.

Subscribe to pull requests, issue comments, pull request reviews, review comments, review threads, check runs and check suites for prompt updates. A signed event that identifies a tracked pull request asks the daemon to check it again. A listener that only sends these notices receives no repository API token. Polling also covers updates without a matching delivery. On GitHub, `wip` recognizes a leading `WIP:` or `[WIP]` in the title. Draft status remains independent.

### Slack

Enable [token rotation](https://docs.slack.dev/authentication/using-token-rotation/) for your Slack app. Give the bot permission to read public and private channel information, receive commands and mentions, and post replies. Copy the redirect URL from Yunta into the app's OAuth settings. Enter the client ID, client secret and signing secret. Choose **Add to Slack**, approve in Slack and return to the original Yunta tab. A pending request expires in ten minutes.

Choose **Add channel**. Select projects directly, follow the projects of one or more teams, or select **All projects** to include new projects in the same scope. A team channel can offer ten apps while a company channel offers 120. The person making a request sees only eligible projects.

Set up the command and event addresses. In the [Slack app settings](https://docs.slack.dev/interactivity/handling-user-interaction/), use the **Interactivity** address for both **Request URL** and **Select Menus → Options Load URL**. The first opens the picker and handles confirmation. The second provides search results.

### Jira

Create [OAuth credentials for an Atlassian service account](https://support.atlassian.com/user-management/docs/create-oauth-2-0-credential-for-service-accounts/). Grant `read:jira-user`, `read:jira-work` and `write:jira-work`. Enter the site URL, cloud ID, client ID, client secret and webhook secret. Choose **Connect with Atlassian**. Open the checkout in **Settings → Projects** and choose **Link Jira projects** under **Incoming requests**. Select the Jira Cloud projects that can send requests here, then choose **Save links**.

### Use or remove a connection

For an issue command such as `/yunta run yunta/fix`, a single eligible project is enough. If several fit, name the project with `--project shop`. Use `--workspace store` too if the project belongs to several workspaces. On Slack you can [choose several projects at once](#choose-a-project-from-slack).

Use **Connection access** to delegate administration or limit who can start runs. **Suspend** stops requests without losing the links. **Change credentials** checks the same account again. **Revoke connection** removes Yunta's access to that account. **Uninstall** removes the shared program after all its connections are gone. Run history and linked accounts stay in Yunta. Remove provider webhooks and revoke app or service credentials at the provider when you stop using them.

An externally managed bridge stays under its operator's control. The command-line options below apply when you run the program yourself.

## Install a bridge

A bridge runs on macOS or Linux, on any computer that reaches your [server](server.md). Install it there by its name:

```sh
yunta bridge install github
```

The program comes from the release of your Yunta, and its checksum has to match. It runs as you and reads your environment, so install only a bridge you trust. `yunta bridge list` shows what is installed and what the server knows. `yunta bridge github --help` has every option.

An administrator of the server creates a token for it. The name of the token is the name of the bridge, and its role lets it do what a bridge does and nothing else:

```sh
yunta token create github --role bridge_relay
```

Keep the token and the secrets of the tool in the environment, where other people of the computer do not read them:

```sh
export YUNTA_SERVER=https://yunta.example
export YUNTA_TOKEN=…
```

Then connect [GitHub](#connect-github), [Jira](#connect-jira) or [Slack](#connect-slack). The bridge listens on a local address. Expose its paths through your HTTPS ingress, and check `GET /healthz` before you send an event.

- `--workflow` is the one a request gets when nobody names one and no rule says it. Without the option it is `yunta/bugfix-repro`, on a server without workspaces. [Install its pack](writing-packs.md) or name another.
- `--project` is where the work goes when nobody names a project and no rule fits.
- `--public-url` is where people open Yunta. With it, the bridge links each decision to its review, which people open with their own permissions.
- To limit a bridge to one project, add `--project <id>` to `yunta token create`.
- To run two programs of one bridge, such as one for each repository, use the same token name and give each its own `--reader`.

In a container, install the bridge in an image of its own:

```dockerfile
FROM ghcr.io/eulke/yunta:latest
RUN yunta bridge install github
CMD ["bridge", "github", "--listen", "0.0.0.0:8781"]
```

`yunta bridge remove github` takes the program away from this computer. When you stop using a bridge, take `bridge:github` out of the workspaces that give it access, revoke its token and run `yunta bridge forget github`. The server then forgets the bridge and every account linked to it.

## Link the accounts of people

Use **Link account** on a managed connection so the link applies to that account. For a bridge that runs separately, an administrator of the server links each external account to one person:

```sh
yunta identity link github octocat alice
```

What comes from a linked account is that person's. They can do what they can do in Yunta, and the log names them and the bridge. `yunta bridge list` shows how each bridge writes an account, and `yunta identity list` whose each one is. You can also link them under **Settings → Linked accounts** on the web or in **Workspaces** on Desktop.

| Bridge | An account | Where to find it |
| --- | --- | --- |
| GitHub | `octocat` | The login, in lowercase. |
| Jira | `5b10ac8d82e05b22cc7d4ef5` | The end of the address of the person's profile. |
| Slack | `T012/U345` | The ID of the Slack workspace, a slash, and the member ID in the person's profile. |

- A linked account is enough to start, stop, resume or close a run, and to speak to its agent. On a server without workspaces that is any run, so link only people who may do it.
- To approve a decision, add a note to it, raise a limit or answer another team's request from a tool, the signed [organization policy](organizations.md) also has to set `trusted_identity_mapping: true`. Without it the bridge answers that it cannot take it, and you do it in Yunta.
- Grant access to the person, or to a `team:<id>` they are in. A bridge does not know the groups of your identity provider, so access that comes only from a `group:<name>` does not count there.
- In Slack, somebody without a link who gives a command reads how to get one, and nobody else sees it. On an issue they get no answer.

## Connect GitHub

Send issue and issue-comment webhooks to `POST /webhook`. The listener verifies `X-Hub-Signature-256`, tracks delivery IDs and ignores bot or marked replies. A command counts once when the webhook of the repository and the one of its organization both bring its comment. Enable the issue label trigger if you want to start from a label. A label added later starts only the work it asks for, not the work the ticket asked for before. [Pull request events](#github) can request a forge sync.

```sh
export YUNTA_GITHUB_WEBHOOK_SECRET=…
export GITHUB_TOKEN=ghp_…
yunta bridge github \
  --repo owner/repo \
  --workflow yunta/fix \
  --public-url https://yunta.example \
  --listen 127.0.0.1:8781
```

A bridge speaks in the repository you give it with `--repo`. When the run of an issue opens its pull request in another repository, the issue gets the link and goes on hearing from the run. To hear from it on the pull request too, start a bridge for that repository, with a `--reader` name of its own.

Post `/yunta note <anchor> <text>` on one line in its own comment. If the comment spans multiple lines, the bridge leaves the original text in GitHub and replies **Note not added**. To keep the line breaks, copy the note into **Add note** in the linked review. To try again in GitHub, post a new single-line comment. Edits to an existing comment do not trigger another attempt.

For direct runs, each review summarizes the open findings, the note count and the effect of each available option. Check the required answers in Yunta. A comment can name a choice but cannot supply structured answers. Use the decision ID in the note command so your feedback reaches the intended review.

If the bridge posts a pull request update, compare the commit in **Yunta verification** with the head you intend to review. A pending result means the run has no current verdict for that commit. A reviewer’s approval does not count as a check. If a command fails, inspect the step, its visits and the available exit code. Open the decision to see the evidence and current choices. A linked reviewer with permission can also use the decision ID in the suggested reply. Open the receipt link after the run finishes to check what it delivers.

## Connect Jira

Send Jira issue and comment events to `POST /webhook`. Use a shared webhook secret or the supported Connect JWT verification. Configure the organization groups that can supply trusted content. The bridge can post formatted comments, PR links and configured issue transitions.

```sh
export YUNTA_JIRA_WEBHOOK_SECRET=…
export YUNTA_JIRA_URL=https://acme.atlassian.net
export YUNTA_JIRA_EMAIL=bot@acme.example
export YUNTA_JIRA_API_TOKEN=…
yunta bridge jira \
  --site-id acme \
  --workflow yunta/fix \
  --public-url https://yunta.example \
  --listen 127.0.0.1:8782 \
  --allowed-org-group engineering
```

For a direct run, the ticket shows the review separately from the transition. Read **What happens next** to distinguish another planning round from implementation. If the review requires answers, open the linked decision in Yunta. The issue comment omits note text and submitted operation inputs.

A change to a ticket starts only the work it brings, such as that of a label you add. A ticket with several runs moves to Done when the last one is over, as long as one of them finished. Until then, the comment of a finished run says which ones are still going. If you open a ticket again, start a run and close it, the ticket stays open.

When only some people can read a comment, the answer of the bridge leaves out what the comment said, because everybody who sees the issue can read that answer. It also leaves out why the command is refused and what it changed, since both can repeat its words. Give the command in Yunta to read why, or open the run to read what changed.

If Jira receives a run update, follow the issue comment to the open decision, stopped run, or final receipt. If Jira denies a transition, the comment stays on the issue. Check the bridge log for the issue key and transition ID, confirm which transitions the service account can perform from the current status and move the issue manually if needed. Replaying a recorded comment leaves the issue status alone.

## Connect Slack

Configure the slash command at `/slack/commands`, event subscriptions at `/slack/events` and interactions at `/slack/interactions`. The receiver checks Slack signatures and timestamps. List the people who can use the bridge at all with `--allowed-user`, once for each member ID.

```sh
export YUNTA_SLACK_SIGNING_SECRET=…
export YUNTA_SLACK_BOT_TOKEN=xoxb-…
yunta bridge slack \
  --workflow yunta/fix \
  --public-url https://yunta.example \
  --listen 127.0.0.1:8783 \
  --allowed-user U0123456789 \
  --channel T0123456789/C0123456789
```

On a server with workspaces, tie each channel to its team with [a rule without a workflow](#give-a-channel-a-repository-or-a-board-its-project), and leave `--workflow` and `--channel` out.

On a server without workspaces, the bridge tells about each run in the channel where somebody asked for it, and in `--channel` about the runs that started anywhere else. Write that channel as the ID of the Slack workspace, a slash, and the ID of the channel. Give the bot access to every channel it writes in.

In a linked thread, the review card summarizes the most serious open finding and where the available choices lead. Required answers move confirmation to Yunta. Use **Open in Yunta** when the public URL is configured, or find the run in **Inbox**. Compare the requested behavior with the proof before approving. A reply or approval alone does not verify an untested condition.

On a server without workspaces, a failure card shows the step, how its last visit ended and, when the run had to come back to it, how many times it ran. Open the review to check the current choices. If another person acts first, the thread shows the recorded decision. Check the receipt separately to see what the run verifies. If Slack cannot acknowledge a post, check the thread before sending it again.

## What travels with a request?

| Start here | Example | What the bridge sends |
| --- | --- | --- |
| GitHub issue | `/yunta run yunta/fix` | Title, body, labels, who asks, and the facts `repository` and `type`. |
| Jira ticket | `/yunta run yunta/fix` | Summary, description, labels, who asks, and the facts `project`, `site` and `type`. |
| Slack channel | `/yunta run yunta/fix Cap webhook retry backoff at 30s` | The words of the command, who asks, and the fact `channel`. |

Labels and facts are what [your rules](#route-work-with-workspace-automations) read.

On GitHub and Jira, an explicit prompt **replaces** the body or description for this request. Omit it to reuse the original. The default workflow request combines title and body. The bridges do not copy the entire comment history.

In Slack, put the essential request in the slash command. Yunta does not fetch the channel backlog.

## Ask for work in several apps

One ticket can need work in several projects. Each project gets a run of its own, with its own folder, branch and pull request, and no run waits for another.

- **By hand.** Send one command for each project, such as `/yunta run yunta/fix --project shop` and then `/yunta run yunta/fix --project mobile`. Words you add take the place of the ticket's description in that run only, as in `/yunta run yunta/fix --project mobile Keep the cart when the app closes`.
- **With a rule for each app.** On a server with workspaces, every [automation](#route-work-with-workspace-automations) that matches a ticket starts its own run. On a server without them, the first rule that matches decides, unless it says [`continue: true`](ingestion-and-adoption.md#send-one-item-to-several-projects).
- **Later on.** Add the label of the second app once you know that it needs work too. Only the rules that the new label brings in start a run, so the work the first app finished is not done again. On a server without workspaces, the rule of the first app needs `continue: true` here too.

`--project` and `--workspace` can stand anywhere in the command. Put them in quotes, or write `--` before them, when they are part of your words.

A request that repeats the ticket, the project, the workspace, the workflow and the words of a run that is not over joins that run. On a server without workspaces, an answer then says which run does the work and how to close it if you want to start again. It also gives the reason of each project that could not start, with the command that asks for the same work in that project alone. When the reason is Yunta itself, send that command if nothing starts in a few minutes. On GitHub and Jira the answer is a comment, and in Slack only you see it.

Connectors installed in Settings require a linked account. When you run a bridge yourself on a server without workspaces, only people the bridge or the server knows can name a project. Nothing starts when somebody else does, and the ticket says nothing about it.

- On GitHub they are the owner of the repository and the members of its organization. GitHub may not say so about a member who keeps that private.
- On Jira they are the people in an allowed group, or every Atlassian account when you set no group.
- In Slack they are the allowed users.
- On any of them, a [linked account](#link-the-accounts-of-people) is enough.

Anybody else can name a workflow where no rule decides it. A ticket gets one run for all the workflows they name, besides the run of the configured one.

On a server with workspaces, your access to the project decides.

## Route work with workspace automations

On a server with workspaces, rules say where work goes. Each [workspace](workspace-and-knowledge.md) has its own. A rule reads who sends the work, its text, its labels and its facts, and it is the same for every bridge:

```json
{
  "id": "checkout-bugs",
  "source": "github",
  "pattern": "retry",
  "project": "checkout",
  "workflow": "yunta/fix",
  "conditions": {
    "labels": ["bug"],
    "facts": { "repository": "acme/checkout" }
  }
}
```

- `source` is the name of a bridge, or `workspace` for what people ask in Yunta. Leave it out to take work from anywhere.
- `pattern` is a word or a phrase of the text, such as `retry`. It can also be a label, or the item as people name it, such as `PAY-*`. `*` alone takes any.
- `conditions` narrow it. The item needs every label and every fact you list. A fact can have `*`, as in `acme/*`, and capital letters do not count. When an item has several values for a fact, one of them is enough.

A rule with a workflow starts work by itself. It has to ask for something: a pattern, a label or a fact.

- Every rule that matches an issue starts a run of its own, in its workspace, its project and with its workflow. Two rules that lead to the same place start one run. A rule that cannot start, for example because its workflow is not installed, does not stop the others.
- A project or a workflow that a person names comes before the rules. When they name only a workflow, the project comes from a rule for that workflow, else from [a default](#give-a-channel-a-repository-or-a-board-its-project), and else from a rule for another one.
- Where no rule fits, the work goes to the `--project` and the `--workflow` of the bridge, if it has them.
- A destination that the person may not use stops the request. It never goes to another project, and private names stay private.
- A request from a rule passes the same checks as any other: whose account it is, preflight, the approval gate of untrusted content and deduplication. The run records which rule brought it.
- Unscoped server administrators and owners of the workspace's organization edit these rules. Delegated workspace administrators do not see them (see [authority boundaries](organizations.md#authority-boundaries)).

Start the bridge with an empty `--trigger-label`, so that the rules choose among all the issues. Its token needs no `--project` when the rules lead to several.

```sh
yunta bridge github --repo owner/repo --trigger-label ""
```

### Give a channel, a repository or a board its project

A rule without a workflow is a default. It starts nothing by itself: it says where a request goes when no rule with a workflow takes it. This one sends what people ask in a Slack channel to a project, with the workflow they name:

```json
{
  "id": "store-channel",
  "source": "slack",
  "pattern": "*",
  "project": "checkout",
  "conditions": { "facts": { "channel": "T012/C345" } }
}
```

Leave the project out too when the channel is for the whole workspace, and people choose one. Delegated workspace administrators can edit defaults.

## Choose a project from Slack

For a connector installed in Settings, send `/yunta run yunta/fix Cap webhook retry backoff at 30s`. In the private reply, open **Choose projects**. Search for one or more projects and select **Review**. Check the destinations, workflow and request, then confirm. Each selected project gets its own request. If your access changes during review, Yunta checks it again before starting work.

For `/yunta request reconcile Check totals`, choose the workspace making the request. Its operation owner decides whether to run it. If you name a follow-up workflow with `/yunta run review --operation reconcile Check totals`, choose its projects too. You still decide when to start the follow-up.

If two workflows match a project, name one before you confirm. If a linked account changes hands, the new person starts a fresh request. **Retry unfinished** keeps completed destinations out of the retry.

When you run the bridge yourself on a server with workspaces, replies are visible only to you. Your access, the rules and the installed workflows say which projects you can choose.

1. Send `/yunta run yunta/fix Cap webhook retry backoff at 30s`. To name a destination, use `/yunta run yunta/fix --workspace store --project checkout Cap webhook retry backoff at 30s`. If several workspaces can take it, the reply has your command once for each.
2. You can also mention `@yunta` in a channel—for example, `@yunta Cap webhook retry backoff at 30s`, `@yunta workflows`, `@yunta diagnose webhook retries stall`, or `@yunta status` inside an existing thread. The bridge replies privately, so decisions and project names stay out of public channel messages.
3. If several projects qualify, use the work ID in the reply and choose one with `/yunta select <work-id> checkout`. A project name in the request can prompt a suggestion. You still choose the project. A missing or inaccessible destination stops the request.
4. Check the workspace, project, workflow and write scope in the private reply. Use `/yunta start <work-id>` to start the run.
5. Check progress with `/yunta status <work-id>`, or `@yunta status` in the originating thread. The thread finds your request across restarts, including after you continue it into an initiative. Supply its ID if the thread contains several requests.

To inspect workflows you can run in a workspace or ask for a read-only routing suggestion before submitting work, use the CLI or Slack commands:

```sh
yunta workspace workflows store
yunta work diagnose store "Webhook retries stall in checkout"
```

In Slack, `/yunta workflows` and `/yunta diagnose <request>` return the same caller-filtered results privately. Diagnosis is read-only and never starts a run, creates a work item, or requests approval on its own—you still review and confirm any destination explicitly.

- **Deterministic by default:** Ranks suggestions locally using only workspace metadata your account can access (authorized projects, installed workflows, matching automation rules, bounded `README.md` headings respecting `permissions_paths_deny`, and workspace knowledge IDs).
- **Explicit model opt-in:** Model-assisted ranking requires both `YUNTA_DIAGNOSIS_MODEL` on the server and an enabled [model gateway](organizations.md#key-through-gateway-and-jwks) configured for Anthropic Messages (policy provider `claude`) or OpenAI Responses or Chat Completions (policy provider `codex`).
- **Policy limits and fallback:** Enforces the active signed organization policy (valid bundle, `providers_allow`, `models_allow`, `network_ceiling`, and `network_hosts_deny`), redacts and bounds outbound candidate metadata, and rechecks live grants and workflows before replying. Diagnosis falls back deterministically whenever opt-in is absent, the gateway path is unsupported, the policy sets any limit of cost or tokens, or the upstream is unavailable.

For work another team owns, ask for an operation they publish to your workspace, such as `/yunta request reconcile --input order-id="ORD 42" Check the totals for order 42`. Repeat `--input KEY=VALUE` for each declared input and quote values that contain spaces or `=`. Slack replies never echo raw input values; the owning team reviews the request and its inputs in Yunta. You can track the request with its work ID without access to their project.

If your own workflow depends on that operation, use `/yunta run yunta/fix --project checkout --operation reconcile --input order-id="ORD 42" Check order 42`. Pass `--input` only when targeting an operation. When the owning team's run finishes, check the request status and confirm your own run with `/yunta start <work-id>`.

Open Yunta for live instructions and decisions. The bridge skips public updates, message shortcuts and thread replies while the server manages workspaces.

On a server without workspaces, the bridge starts runs directly. Each run gets a message of its own in the channel, and the thread of that message belongs to that run alone. A reply there from a linked account goes to the agent at work. When several work at once, only you see the answer, which lists them, and you name one with `/yunta say --session`. When none does, the reply stays between the people in the thread. A command in the channel goes to [the run it fits](#continue-a-run) among those that started there, or to the one you name with `--run <id>`. Use a decision card, a thread message shortcut or the confirmation dialog for decisions.

## Continue a run

This is for a server without workspaces. With workspaces the runs belong to teams, and a tool is read by people of no team, so there you go on in Yunta. The bridges for GitHub, Jira and Slack say nothing there of what happens in a run, also when a workspace gives one of them access.

Check the run revision on a decision notification and open the linked review for the latest evidence. Review open findings before choosing an option. When a step fails, retry repeats that step on the same base. Stop preserves the run history.

- When a ticket or a Slack channel has several runs, the bridge looks for the one your command is about. `/yunta resume` goes to the stopped run, and `/yunta decide <option>` to the one that waits for a decision. When more than one could take it, none of them gets it. The answer lists each run with its project, and your command ready to copy with `--run <id>` in it. Only somebody who can act on a run gets that answer, and in Slack nobody else sees it. `/yunta say` always asks while two runs are not over, because an agent would act on words meant for another one.
- Add a live instruction with `/yunta say Keep the existing currency rounding`. If several sessions are active, identify one with `--session`.
- Use `/yunta note <address> <text>` for a review note. A note stays attached to the selected passage. If several decisions are open, use `--decision` with the ID the bridge lists.
- Read the available options before using `/yunta decide <option>`. The same workflow checks apply to every client. A bridge cannot accept a change while the engine offers only retry and stop.
- Go on with a stopped run with `/yunta resume`, and with a failed step with `/yunta decide retry`. Add `--model codex/gpt-6.3-astra:high` to either for another model, written [as in the shell](../reference/cli-and-config.md#pick-the-models-of-one-run). `resume` also takes `--agent-profile <name>` to switch to another configured agent profile. With a model that cannot be used, nothing changes and the bridge tells you why.
- In Slack, see how the run goes with `/yunta status`, or another one with `/yunta status <run-id>`: what it works on or waits for, and how much of its limit it used. Only you read the answer. On GitHub and Jira everybody would, so open the run in Yunta.
- When the run reaches its limit, the message lists the amounts you can grant and what each one leaves. In Slack each amount is a button that asks you to confirm. On GitHub and Jira, comment `/yunta decide grant $10`.
- Raise a limit before a run reaches it with `/yunta grant $10` for its cost or `/yunta grant 10M` for its tokens. `--cap` and `--node` name [another limit](recovery.md#raise-another-limit). In Slack, **Raise the limit** on the status of a run opens the same question in Yunta.

After a decision, a resume or a grant, the bridge says what the engine applied, such as `Granted the run 5 more visits` or the model the run goes on with, and warns you as a start would. It says so without waiting for the run.

When a command is refused, the bridge names the command and says why, in the words the shell prints:

```text
invalid: /yunta decide retry --model acme/haiku
Unknown provider `acme`.
fix: Use one of: claude, codex, antigravity.
```

Refused commands never expose raw internal `[rule]` tags. When a daemon fault occurs, the reply includes `Fault ID: <id>` for correlating with server logs. Either answer comes where you wrote the command:

- In Slack you read it in the reply to the slash command, in the dialog after you confirm a decision, or in a private message in the run's thread.
- On GitHub and Jira you read it in one comment on the issue or pull request.

An accepted command that changes none of that, such as a note, gets no message.

A folder of the server reads `[REDACTED]` in the answer, because people from outside can see a ticket.

The bridge answers a command once, also when the service delivers it again. To try again, write the command again. A person Yunta does not know, or who may not give that command, gets no answer on an issue. For `/yunta run`, it is enough that [the bridge knows them](#ask-for-work-in-several-apps). In Slack, whoever may not do what a slash command asks for reads **This request is unavailable here**, which does not say whether that run or project exists. A command that Yunta fails to handle gets no answer either: the webhook gets an error status, so the service can deliver it again.

## Check an unconfirmed request

If the channel gives no confirmation, check **Delivery → Work items → History** before repeating a workspace request. The history links the request to its runs and receipts. You can also use `yunta work show <work-id>`. If a run follows another one, its history names that run.

In Slack, use `/yunta status <work-id>` in the original channel. The private reply points you to **Inbox** for a stopped run or to the request history if you cannot inspect the run. A timeout can leave the result unknown. Check whether Yunta already lists the request before you send it again.

On a server without workspaces, check **Runs**. If a comment or transition fails, open the run to see which action Yunta records.

## Check the round trip

Use a test issue on a connected project, inspect the run ID and wait for a decision. If it never appears, check webhook delivery and signatures, then inspect routing and trust. If a command changes nothing, read the bridge's answer to it. With no answer, check whether the account is linked and what that person may do. A repeated delivery gets the same run, also when that run is over.

A bridge hears what happens from its first start on. What runs did before that stays in Yunta.

When the server cannot take a change of a ticket for the moment, for example because as many runs as it allows are at work, the bridge answers `503` and does not count the delivery as seen. Work that did start is not started twice when the delivery comes again. Jira sends it again by itself, up to five times, each five to fifteen minutes after the one before. On GitHub, open the webhook's recent deliveries and choose **Redeliver**. Whoever wrote a command reads in the answer that there is no room, and writes it again later.

[Write your own bridge](writing-bridges.md) · [Manage organizations and access](organizations.md) · [Route a custom work item](ingestion-and-adoption.md)
