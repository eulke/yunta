# Set policy across projects

A team wants every repository to use approved providers and protect the same checks. Put those limits in an organization policy; project owners can narrow them. Solo and local developers do not need organizations, teams, or workspaces—start directly with [project configuration](configure.md).

**Rollout order** · Define the limits → Sign the bundle → Verify the active policy → Check a representative workflow → Inspect the audit trail

## Organizations, teams, and delegated workspace administration

Organizations, teams, and workspaces are optional for solo or local use. Until the first organization or workspace is saved, the server allows access without workspace grants. One server-wide signed policy stays in effect across every organization and workspace.

**Plan a brief rollout window before the first save.** Saving the first organization or workspace immediately activates workspace grant checks across the entire server, including unassigned projects. Non-admin callers lose access to projects without a workspace grant until matching workspaces are saved, and checks stay active even after all organizations, teams, and workspaces are removed:

1. Confirm an unscoped server administrator token is available, check `yunta workspace enabled`, and choose a short rollout window.
2. Prepare organization, team, and workspace JSON files beforehand so every active registered project has an owning organization, team, and workspace grants ready.
3. Run the organization, team, and workspace save commands back to back to minimize the access gap, then verify access with a non-admin account.

### Ownership and isolation

- An **organization** owns a disjoint set of registered projects and lists owners (`<user>` or `group:<name>`).
- In **Settings**, choose the organization. Its owners and server administrators can set **Agents** and **Delivery** defaults even before adding a project. A project uses its current owner’s defaults when it starts a run. To set exceptions, open **Projects** and choose the checkout. To publish pull requests, [select a provider and confirm access for that project](../reference/cli-and-config.md#select-a-pull-request-connector).
- A **team** belongs to one organization, lists `<user>` or `group:<name>` members, and owns projects exclusively within that organization. **Team ownership or membership alone grants no project access**—grant access through a [workspace](workspace-and-knowledge.md) (for example, to `team:<id>`).
- A **workspace** binds to at most one organization, shares projects owned by that organization across sibling workspaces, grants project access to users, `group:<name>` groups, same-organization `team:<id>` subjects, or a [bridge](writing-bridges.md#act-by-itself) as `bridge:<name>`, and names delegated workspace administrators.
- The server refuses cross-organization project sharing, `team:<id>` grants, and published operation consumers, as well as organization reassignment, stale revisions, and deletions of referenced records.
- Non-owner reads hide unrelated organizations and teams, redact owner and teammate identities, and filter projects to authorized scope. Consumer workspaces see only published operation names and declared input/output contracts—never owning workspaces, target projects, workflows, or sibling consumers.
- Team membership updates and revocations take effect immediately across reads, runs, work requests, and live subscriptions.

### Authority boundaries

- **Global administrator** (`Admin` role with an unscoped token) holds implicit full project rights and controls creating or deleting organizations, assigning registered projects, teams, workspaces, and server-wide policy.
- **Organization owner** (listed in `owners` with an unscoped token) updates an organization's name and owners and manages teams and workspaces (including published operations and [automations](bridges.md#route-work-with-workspace-automations)) inside owned organizations, but cannot create or delete organizations or change registered project assignments. Ownership alone grants no project access.
- **Delegated workspace administrator** (listed in `administrators` with an unscoped token) updates only the `members` of that workspace and its defaults, the [rules without a workflow](bridges.md#give-a-channel-a-repository-or-a-board-its-project). Delegation grants no project access, hides the rules that start work by themselves, refuses changes to all other workspace fields or deletion, and blocks granting or elevating the administrator's own access directly, through a group, or through a team.
- Token role, project scope, and the server-wide signed policy always cap effective access; project-scoped tokens never hold administrative rights.

### Manage organizations and teams from the CLI

```bash
yunta organization list
yunta organization save --id acme --name "Acme" --owner olivia --project shop --project mobile
yunta organization remove acme --revision 1

yunta team list --organization acme
yunta team save --id checkout --name "Checkout" --organization acme --member alice --member group:web --project shop
yunta team remove checkout --revision 2
```

Both `yunta organization save` and `yunta team save` also accept `--file <path.json>` with the corresponding resource object.

## Grant project access

Create a [workspace](workspace-and-knowledge.md) to grant a person, an identity provider group (`group:<name>`), or a same-organization team (`team:<id>`) access to a project. A person's strongest matching grant applies within that workspace. The token role and project scope still restrict each action. An unscoped administrator manages the catalog, and organization owners or delegated workspace administrators manage their authorized scope.

A reader can inspect a project. A runner can also start work. An approver can also answer decisions and accept [requests from other teams](cluster-and-initiatives.md#request-work-from-another-team). The server-wide signed policy still governs providers, limits of cost and tokens, and approvals.

Project history follows the registered project across workspaces. Share a project only with people who may see its runs. To share an operation without that visibility, publish it from the owning workspace. Workspace knowledge selection limits the sources a session can use. Each source still applies its own project and group rules.

## Policy ceilings and monotonic clamping

An organization policy sits above project and person configuration layers and expresses ceilings only:

- `providers_allow` and `models_allow` restrict which providers and models any project can invoke ([allow models](#allow-models)).
- `allow_personal_private_gateways` (default `true`) controls whether developers can give a provider an `access: private` gateway in personal configuration; setting it to `false` permits private gateways only on providers an organization or machine configuration layer declares.
- `network_ceiling` (`none` < `allowlist` < `open`) and wildcard-capable `network_hosts_deny` (`*.example.com`, glob patterns, and canonical loopback aliases `localhost` / `127.0.0.1` / `[::1]`) limit egress reach at preflight, run start, `config.check`, and each launch. A run that already started meets a lowered `network_ceiling` at its next launch: the step fails with `launch_refused` and the issue's fix, and retry launches again once the policy allows it; `network_hosts_deny` is also checked when a run resumes. Under `network_ceiling: none`, only built-in provider API hosts or the gateways of providers an organization or machine layer declares (filtered by `network_hosts_deny`) are permitted; personal gateways and project-declared `providers.*.hosts`, `mcp.*.hosts`, and `commands.*.network` are rejected. The ceiling speaks of other machines, so a step may still declare `network: [localhost]` for the servers its tests start. To forbid that too, put `localhost` in `network_hosts_deny`. Machine and organization config layers can also pin `network.upstream_proxy` and `network.ca_bundle` so lower layers cannot redirect outbound proxy traffic or replace corporate TLS roots.
- `permissions_paths_deny`, `guards_required`, `ask_floor`, `sandbox_external_forbid`, and `packs_publishers_allow` enforce repository write denials, mandatory guard commands, unbypassable approval gates, native confinement requirements (including on `box.run` and `run.resume`), and permitted pack publishers. An organization configuration layer with `permissions.system.allow: []` keeps [the services and devices of each machine](../explanation/security-and-sessions.md#what-a-box-uses-of-your-machine) closed to every box.
- `execution` (`local` or `remote_only`) forces sensitive repositories to execute exclusively on the team server (including `box.run` and `run.resume`).
- `no_self_approval` persists run starters in SQLite so the actor who started a run cannot resolve its approval gates even across daemon restarts.
- `max_cost_per_run`, `max_cost_per_day`, `max_cost_per_month`, and the same three in tokens, [limit what each project spends](#limit-what-projects-spend).
- `rate_limit_per_minute` caps the requests of each person.
- `redaction_patterns` adds regular expressions to the secret filter across daemon logs, `daemon.diagnose`, and command outputs.
- `metrics_allowed`, `actor_attribution_ceiling` (`none`, `team`, `individual`), and `learning_allowed` toggle aggregate metrics (`GET /metrics`, `run.stats`, `metrics.*`), per-actor/per-team attribution ceilings across learning signal writes and reads, and learning independently.

Lower configuration layers can tighten ceilings further but can never widen them.

### Limit what projects spend

No organization has a limit until an administrator sets one. Each limit takes a cost, tokens, or both, and the first one reached holds:

```json
{
  "max_cost_per_run": "$50",
  "max_cost_per_day": "$100",
  "max_tokens_per_day": "300M",
  "max_cost_per_month": "$1,500"
}
```

| Key | What it limits |
| --- | --- |
| `max_cost_per_run`, `max_tokens_per_run` | Each run, whatever limit the run has. Nobody can raise a run over it. |
| `max_cost_per_day`, `max_tokens_per_day` | Each project in a day. |
| `max_cost_per_month`, `max_tokens_per_month` | Each project in a month. |

- **Each project has its own count.** The limit of a day is not shared between projects. A day starts at midnight UTC, and a month on its first day.
- **At the limit, the project stops.** Its runs stop before their next message to a model, new runs do not start, and nobody can ask in the side chat. The screen says when the next day or month starts.
- **Nobody resumes those runs on their own.** When the next day or month starts, or when an administrator raises the limit, a person resumes each run they still want.
- **A change holds at once,** also for the runs at work.

In the web app, open **Settings → Server policy**. Under **Limits**, each line shows the project closest to it. `yunta policy status` shows the same. The daemon that runs a project counts what it spends. Add `execution: remote_only` when every run has to count on the team server.

### Hide prices

Put `economics` in `metrics_groups_deny` to keep dollars from people. Runs, receipts, Health and messages then show tokens, and a limit in dollars shows as a percentage: `89% of its limit`. A cost limit still stops a run. People see no amounts to choose when they raise it, so they write their own.

- **Settings and policy:** the limits and prices written there show in dollars only to an administrator, who can change them. Everyone else reads the same pages without them.
- **Workflows:** a workflow shows as its author wrote it, with its `max_cost`. So does any file of a repository that a person can open.

### Allow models

Most organizations try a version before everyone uses it. List in `models_allow` the versions people may run:

```json
{ "models_allow": ["claude-opus-5-5", "claude-haiku-5-5", "codex/gpt-6.2-sol"] }
```

A version that comes out stays off until someone adds it, and stops nobody meanwhile: an agent profile that follows `Latest Opus` runs the newest Opus you allow. Screens show the others as not allowed, and `yunta provider models` marks them. In the web app, **Settings → Server policy → Allowed models** writes this list for you.

- **What an entry names:** an exact ID (`claude-opus-5-6`), a family (`opus`) or `*` for every model, after its provider when you want only that one: `claude/opus`, `codex/*`. What stands before the first slash is always the provider. The ID of a CLI there means every profile that runs that CLI, and the name of a profile means that profile alone. An exact ID also covers that version under the ID a cloud or a gateway gives it, such as `us.anthropic.claude-opus-5-6-v1:0`.
- **Providers no entry speaks of** are off, for `yunta box run --provider` too. A provider that only one project defines counts as well, so allow it by its name or by the ID of its CLI. An entry without a provider speaks of all of them.
- **A whole family or provider:** `claude/opus` and `claude/*` also allow each version that comes out, so people run it that day. An ID with no version in it, such as `gemini-carbon`, is the name of its family too and does the same. The web app says `new versions too` next to those.
- **What is judged:** the exact version a session would launch, including choices from an agent profile, a fallback or a person. A provider's default is refused when the provider does not say which model it is, so set a version on those agent profiles. The CLI's list says which version a rule stands for, so a start whose CLI gives no list refuses the rule (`models_not_listed`), unless you allow the whole provider.
- **A run that already started** meets the list each time it launches a session, and before each turn of one. A model you take off while a step works on it gets no other turn. The step fails and says so, and `retry` takes [another model](recovery.md#go-on-with-another-model) for it. The run then goes on to the next step.
- **A CLI that changes the model:** Claude Code and Codex can [put another model in the place of the one they were asked for](../reference/language.md#when-a-cli-changes-the-model). Yunta judges it when the CLI says so, which is after the change: it cannot prevent it, and files it already wrote can be there. From then on nothing it says is taken, and no file or command its CLI asks for is approved. A model you do not allow stops the session, even when the CLI is back on the first one by then, and a step of a plan it worked on does not count as done. Yunta tries the next entry in the agent profile's `fallback` list. If none remains, the step fails and asks a person. Behind a gateway, a name Yunta cannot place is judged only when the CLI says that it moved to it.
- **An empty list** allows every model.

## Signed policy bundles (zero per-step network calls)

Inspect or update organization policy through CLI or MCP:

```bash
yunta policy status
yunta policy save org-policy.json
```

A policy holds until you save another. When someone has to review it by a date, give it an end with `--ttl-ms`: from then on nothing starts until an administrator saves a policy again, there or in **Settings → Server policy**.

The team server signs each policy bundle with Ed25519, persists the signed bundle in SQLite `policy_state`, and verifies its Ed25519 signature on reload. Every runtime check evaluates directly against the verified in-memory bundle without per-step network calls. A tampered bundle is refused.

## Key-through-gateway and JWKS

When the optional included model gateway is enabled (`--gateway-upstream <url>` + `--gateway-api-key-env <env>`, or `YUNTA_GATEWAY_UPSTREAM` / `YUNTA_GATEWAY_API_KEY`) on a remote listener (`--listen`), every newly opened session of a CLI that speaks the API the configured `YUNTA_GATEWAY_PATH` names (Claude Code for a path ending in `messages`, Codex for one ending in `responses`; no CLI for a Chat Completions path, and never Antigravity or a custom ACP agent) automatically receives a short-lived RFC 7515 EdDSA JWT run token (`YUNTA_RUN_TOKEN`, routed via `YUNTA_GATEWAY_URL`, `YUNTA_GATEWAY_HEADER`, and provider base URL/token environment variables, pinned to the exact gateway `(host, port)` endpoint in the session egress proxy, and added to the session redactor) rather than raw provider API keys:

- `GET /.well-known/jwks.json` publishes the server's RFC 8037 Ed25519 (`OKP`) public key so external corporate gateways can verify the exact same JWT run tokens.
- `POST /gateway/v1/messages` (plus `/gateway/messages`, `/gateway/v1/responses`, and `/gateway/v1/chat/completions`) verifies the EdDSA JWT signature, expiration, allowed model list, and the token's `max_tokens`, injects the server-side provider API key, and streams HTTP/HTTPS and `text/event-stream` SSE responses directly from the upstream provider endpoint without buffering. `max_tokens` is what the run may still use when it has a limit in tokens, counted as the run counts them. A run with no such limit has none in its token.

## Signed `yunta/verified` pull request check

When a run completes on a team server with a linked pull request and verified receipt, the server publishes a `yunta/verified` commit status check tied to the exact commit SHA, workflow digest, and receipt digest for branch protection.

## Separate protocol audit trail

Every RPC invocation—including RBAC denials and policy rejections—is recorded in a separate protocol audit log that never mixes into per-run event logs:

```bash
yunta audit export
yunta audit export --jsonl
```

## Rootless container deployment

[Containerfile](../../deploy/Containerfile) packages the `yunta` server binary as a non-root user (`uid 10001`) with `bubblewrap` (`bwrap`) installed so each session runs inside the same Linux confinement box as on bare metal. Grant unprivileged user namespaces in your container runtime profile (`seccomp` and `apparmor` settings matching the Linux confinement guide) so `bwrap` can mount session sandboxes cleanly.

Uncover the `/proc` of the container too. A container covers parts of it by default, and then the kernel gives a sandbox no `/proc` of its own, so an agent reads the names and the arguments of every process that the one of the container shows:

| Where the container runs | What to set |
| --- | --- |
| Docker | `--security-opt systempaths=unconfined` |
| Podman | `--security-opt 'unmask=/proc/*'` |
| Kubernetes | `procMount: Unmasked` in the `securityContext` of the container, and `hostUsers: false` in the pod |

Docker and Kubernetes uncover parts of `/sys` with it. Kubernetes needs nodes that run pods in user namespaces, and refuses `Unmasked` in a namespace that enforces the `restricted` Pod Security Standard.

[Organize workspaces](workspace-and-knowledge.md) · [Configure authentication](server.md) · [Classify incoming work](ingestion-and-adoption.md) · [Understand the security model](../../SECURITY.md)
