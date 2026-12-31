# CLI and configuration reference

Every `yunta` subcommand calls the daemon over JSON-RPC 2.0. Pass `--json` for structured payloads or `--tsv` for headerless tab-separated rows.

## Global flags

| Flag | Environment variable | Purpose |
| --- | --- | --- |
| `--json` | — | Print raw protocol JSON views instead of formatted terminal output |
| `--tsv` | — | Print headerless tab-separated records with zero ANSI escape sequences. A field with several values holds `name=value` pairs split by `;`, such as `repeat_visits.after_failure=25;open_findings=1` |
| `--color <auto\|always\|never>` | `NO_COLOR` | Control ANSI terminal color output |
| `--glyphs <auto\|unicode\|ascii>` | `YUNTA_GLYPHS` | Select Unicode or 7-bit ASCII boxes and sparklines |
| `--socket <path>` | `YUNTA_SOCKET` | Connect to a specific local Unix daemon socket |
| `--server <url>` | `YUNTA_SERVER` | Connect to a remote HTTPS team server |
| `--token <token>` | `YUNTA_TOKEN` | Authenticate to a remote server with a bearer token |
| `--no-tui` | `YUNTA_NO_TUI` | Stay in plain CLI mode instead of launching the full-screen TUI |
| `--verbose` | — | Show allowlisted technical metadata (`code`, `rule`, `fault_id`, `retry_after_ms`) on errors |

## Core workflow and run commands

| Command | What it does |
| --- | --- |
| `yunta init [--dry-run] [--force]` | Detect providers and tests, create `.yunta/config.yaml`, and install `starter` and `workflow-builder`. Repeating the command keeps existing configuration and packs unless you pass `--force` |
| `yunta list [--runs] [--all]` | List available workflows, or active and finished runs with `--runs --all` |
| `yunta new <name> [--shape <shape>]` | Scaffold a new workflow YAML file (`one-node`, `tasks`, etc.) |
| `yunta new <name> --from-run <run-id>` | Verify the receipt, check its `workflow_outputs.workflow` text as YAML, and save it under an unused name. Incompatible with `--shape` and `--force`. [Build a workflow from an example](../guides/writing-workflows.md#build-a-workflow-from-an-example) |
| `yunta show <workflow>` | Inspect a workflow's declared inputs, gates, and revision |
| `yunta check <workflow> [--profile untrusted-safe]` | Validate workflow references, routes, permissions, and expressions statically |
| `yunta check --config [path] [--scope project\|person]` | Validate configuration YAML layers without starting a run |
| `yunta graph <workflow\|--run <id>> [--format mermaid]` | Render a workflow dependency graph (`diagram`, `mermaid`, `dot`, `json`) |
| `yunta workflow usage <workflow> [--project NAME]` | Show what the last six runs of a workflow used, and the last six sessions of each of its steps |
| `yunta run <workflow> [request]` | Start a run and follow it until it finishes, stops, or waits for a person (`--input KEY=VAL`, `--gate GATE=OPT`, `--ask always`, `--base REF`, `--with-changes`, `--model PICK`, `--agent-profile PATH=PROFILE`, `--follows RUN` to [start after a stopped or finished run](../guides/cli.md#follow-a-finished-run), and `--max-cost AMOUNT` and `--max-tokens AMOUNT` to [limit this run](../guides/costs-and-limits.md#set-a-limit)); it follows from the start's answer, given as soon as the run exists, so a terminal shows the run's progress while its nodes run, and `Ctrl+C` stops following (exit `130`) while the daemon drives the run on; `--detach` prints that answer, usually `running`, and returns. Unless `--json` or `--tsv` is set, the command asks the preflight first, with `--detach` too, to report warnings and, in a terminal, the model of each step. A start can warn of what that check did not know, as when it is the first to ask a provider for its models, and those warnings print on stderr before the command follows the run. `--json` keeps them in `warnings`. A followed run the engine failed to drive and stopped exits `1` in every output mode; the run's text view names the stop (`engine fault`) and `--json` carries `stop_reason` |
| `yunta status <run-id> [--follow] [--full] [--node <path>]` | Show run status with what it used, live map, or a specific node; `--full` adds the cost of each step and session; `--follow` stays attached through [pull request signal waits](language.md#follow-a-pull-request). Like `yunta run` and `yunta resume`, it exits with `3` when the run needs a person's decision and `1` when the engine fails to drive it |
| `yunta read <run-id> [--step <node>\|--plan] [--visit <n>]` | Read a run from top to bottom: what was asked, what each agent did, the plans, checks, decisions and the change. `--step` reads what the agents of one step said and did in its last visit, or what a command printed and how it ended, and `--plan` the plan the run follows with its proofs. `--visit` reads an earlier visit of the step, or the plan written in it, counted from 1 |
| `yunta changes <run-id> [path]` | List the files a run changed with how many lines each, or show the changed lines of one file |
| `yunta ask <run-id> [question]` | Ask what a run is doing, why, or what comes next, without touching it. The answer grows on a terminal and names what it read. Ctrl-C stops it and exits `130`, and an answer that failed exits `1`. Without a question, show what you asked before and what you could ask |
| `yunta decide <run-id> [option]` | Inspect a waiting gate, attach inline notes (`--note PART TEXT`), or resolve an option (`--text`). With an option, the notes are recorded with the answer or not at all, and the command says where the text and each note go. `retry --model PICK` repeats a failed step with another model. What a start would warn about in that model, or in the agent profiles `rebind` applies, prints on stderr before the run goes on (with `--json` it is in the answer). In a terminal the command returns once the answer is recorded; when its output goes elsewhere, it follows the run until it settles, and exits `1` when the engine failed to drive it |
| `yunta say <run-id> [message] [--interrupt]` | Steer or interrupt a live provider session |
| `yunta open [run-id]` | Open the local web workspace (or a specific run) in a browser |
| `yunta tui` | Open the interactive Ratatui terminal workspace |
| `yunta mcp` | Run the control MCP server over stdio for Claude Code, Codex, or another MCP client |

## Lifecycle, receipts, and recovery commands

| Command | What it does |
| --- | --- |
| `yunta receipt <run-id>` | Print the recorded evidence receipt for a run |
| `yunta verify <run-id> \| --queue-item <id>` | Verify receipt integrity against recorded events without re-running code |
| `yunta stats [run-id] [--workflow <workflow>]` | Show what your runs cost in total, with their tokens, sessions and time, and the part of each model |
| `yunta events <run-id>` / `yunta events --public --reader <name>` | Inspect raw run events or poll the public event stream (`yunta events ack <reader> <cursor>`) |
| `yunta stop <run-id>` | Pause a live run |
| `yunta resume <run-id> [--model PICK \| --agent-profile <name>] [--grant <amount> [--cap <cap>]]` | Resume a stopped run over its intact worktree, with another model or another configured agent profile when you say so. `--grant` raises a limit of the whole run first, in the notation of `yunta grant`. It prints on stderr what a start would warn about in either, then follows the run as `yunta run` does, with the same `Ctrl+C` and exit codes, and says the model the run goes on with. `--json` prints `run` as it settled, `model` and `warnings` |
| `yunta grant <run-id> <amount> [--cap <cap>] [--node <path>] [--preview]` | Raise a limit on a live or stopped run. `'$10'` raises its cost and `10M` its tokens. `--cap` names another limit: `visits` of the run, or `session_cost`, `session_tokens`, `wall_time`, `memory`, `processes`, or `disk`, at the node `--node` names or, without it, at every node. `cost`, `tokens` and `visits` belong to the run and take no node. The amount takes the notation the configuration takes for that limit (`10m`, `512MiB`). `--preview` shows the amounts to choose from and grants nothing |
| `yunta sync <run-id>` | Ask the forge about a run's pull request. The answer settles the gate that waits for it, and the command then waits until the run finishes, stops, or needs a decision. A finished run shows what became of its pull request |
| `yunta close <run-id>` / `yunta delete <run-id> [--force]` | End a run and drop its worktree (`close`) or permanently delete its record (`delete`) |
| `yunta prune --dry-run \| --apply [--finished]` | Bulk-delete closed (and optionally finished) runs and unreferenced worktrees |
| `yunta gc [--dry-run]` | Reclaim orphaned worktrees and unreferenced content-addressed blobs |
| `yunta doctor [--rebuild] \| [--box [--provider <id>] -- <cmd>]` | Check host readiness, rebuild SQLite projections, or probe the OS confinement box (with the network of a provider's launch) |
| `yunta migrate --check \| --apply [--offline]` | Inspect or apply forward storage and advisory configuration migrations |
| `yunta backup <dest>` / `yunta restore <src>` | Take a live checksummed backup or restore offline while the daemon is stopped |
| `yunta diagnose [run-id] [-o <archive.tar.gz>]` | Export a redacted diagnostic bundle for incident triage |

## Team, server, and platform commands

| Command | What it does |
| --- | --- |
| `yunta daemon <status\|start\|restart\|stop\|install>` | Manage the local Unix daemon, remote HTTP listener, or user service unit |
| `yunta login [--device]` / `yunta logout` | Authenticate via OIDC PKCE or Device Flow to a remote server |
| `yunta token <create\|list\|revoke>` | Issue and manage scoped RBAC bearer tokens |
| `yunta project <list\|add\|remove>` | Manage registered repositories on a daemon |
| `yunta project show [name]` | Show where a project lives and what its runs can start from: its base, the branch checked out, its branches, and how many files are uncommitted. It also says so when the project has no configuration yet. Without a name, the project of the current directory |
| `yunta pack <list\|add\|update\|remove\|audit\|new>` | Install, update, and verify SHA-256 locked workflow packs |
| `yunta provider <list\|status\|models\|prices\|plans\|probe>` | Inspect installed provider CLIs, allowed hosts, and each agent profile’s model, list the models of each provider (`models [--refresh]`), show what each model costs and who sets its price (`prices [--refresh]`), show how much of each plan is used (`plans [--refresh]`), or show how a provider would launch and prove each step (`probe <id> [--loads run\|person] [--turn]`) |
| `yunta run <workflow> --preflight` | Check the exact target, inputs, issues and the model of each step without starting |
| `yunta settings list` / `yunta settings show <owner>` | Find shared defaults and inspect one owner’s settings and affected projects |
| `yunta settings set <owner> <key> <value>` / `yunta settings unset <owner> <key>` | Review with `--dry-run`. Set a JSON value or plain text, or remove the shared setting. `set` accepts `--literal`. |
| `yunta config get <key>` | Inspect a dotted key in one layer and its effective value when available |
| `yunta config set <key> <value> [--literal] [--dry-run]` | Set a JSON value or plain text. Use `--literal` to keep JSON-looking text as a string |
| `yunta config unset <key> [--dry-run]` | Remove the local override. Field commands use project scope by default and accept `--project NAME` or local `--scope person` |
| `yunta config [show\|save <file>]` | View merged configuration or save with compare-and-swap validation |
| `yunta policy [status\|save <file>]` | Inspect or update signed organization policy ceilings, with the project closest to its limit of the day and of the month |
| `yunta schedule <list\|set\|fire\|remove>` | Manage restart-idempotent UTC cron schedules |
| `yunta webhook <list\|set\|remove>` | Manage HMAC-SHA256 signed outbound webhooks |
| `yunta bridge catalog --publisher <author> <directory>...` | Print a candidate [private catalog](../guides/writing-connectors.md) without running the supplied programs |
| `yunta bridge install <name\|path>`, `remove <name>` | Install a [bridge](../guides/bridges.md) of the release or a program of your own on this computer, or remove one |
| `yunta bridge list`, `forget <name>` | List the bridges here and on the server, or have the server forget one with every account linked to it |
| `yunta bridge <name> [options]` | Run a bridge with options of its own, which `--help` after its name lists |
| `yunta identity link <bridge> <account> <person>`, `unlink`, `list` | Say whose an account of a bridge's tool is |
| `yunta knowledge <sources\|resolve\|search\|get\|sync>` | Inspect, search, and sync federated knowledge sources |
| `yunta learning <signals\|proposals\|trigger\|dismiss\|purge-run\|purge-actor>` | Manage outcome signals and draft PR learning proposals |
| `yunta metrics <summary\|flaky\|export>` | Query Health metrics, flaky tests, and OpenMetrics output |
| `yunta merge-queue <status\|enqueue\|pause\|resume\|evict>` | Manage the PR-only merge queue (alias: `yunta queue`) |
| `yunta initiative <check\|define\|start\|list\|pause\|resume\|abort>` | Coordinate ordered multi-repository rollouts |
| `yunta adoption <status\|promote>` / `yunta deployment status` | Track gradual adoption levels and report deployment outcomes |
| `yunta workspace preview` | Preview branch and worktree naming templates before running |
| `yunta ingest submit <envelope.json>` | Submit a normalized external work item, and list the run of each project it needs work in |
| `yunta audit export [--jsonl]` | Export the separate protocol authorization audit log |
| `yunta schema [document]` / `yunta completions <shell>` | Print JSON schemas or generate shell completion scripts |

## Configuration layers and merge order

Yunta reads settings in this order. Later layers can replace defaults and tighten limits. They cannot widen a ceiling such as a timeout or host allowlist.

1. **Machine** supplies host defaults such as `sandbox: external` inside a dedicated VM or a corporate `network.upstream_proxy`.
2. **Operator configuration** (`<data_dir>/org-config.yaml` or `YUNTA_ORG_CONFIG`) applies across the installation, including its organizations. It supplies limits, prices and gateways. A separate [signed policy](../guides/organizations.md#policy-ceilings-and-monotonic-clamping) constrains every layer. See [allowed models](../guides/organizations.md#allow-models).
3. **Shared defaults** come from exactly one owner. A registered project uses its organization. Other projects use Personal on a local installation or Server on a shared server. An owner can share agent profiles, role assignments, side chat choices, pull request titles and polling, and merge queue settings.
4. **Private settings** (`~/.yunta/config.yaml`, mode `0600`) belong to local use on this computer. A remote server, an organization project or a relayed request skips this file.
5. **Project** (`.yunta/config.yaml`, committed in Git) supplies repository commands, workspace templates, narrower limits and exceptions. Names that point at the same checkout share the file. `starter_agent_profiles` supply a profile only when no layer defines it under `agent_profiles`.

> [!WARNING]
> Project-scope `.yunta/config.yaml` is untrusted repository content. Yunta rejects `prices:`, `providers.<id>.gateway`, `providers.<id>.loads`, `secrets:` source bindings (`env`, `file`, `exec`), a named `forge.connector`, `network.upstream_proxy`, `network.ca_bundle`, `side_chat.agent_profile`, `permissions.system`, `sandbox: external`, and `knowledge.sources` with `kind: local` inside project YAML fail-closed.

### Select a pull request connector

Yunta reads each repository from Git. Connecting an account, choosing a provider and enabling publication are separate actions. Local work needs none of them.

1. In **Settings → Connectors**, [install and authorize a connector](../guides/bridges.md#install-a-connector-in-settings) for the intended owner. Refresh the account’s repositories if the checkout is missing.
2. Open **Delivery** for that owner and choose the provider. Review the affected projects and open runs before confirming. **Off** pauses publication and follow-up for this owner. You can still manage saved project permissions while publication is off.
3. Choose **Manage project access** and open a project. Under **Pull requests**, choose **Enable pull requests**, check the detected repository and select a matching account. Confirm access or request approval. Even a single match needs confirmation. A provider change never transfers permission to a different account.

New runs use the choice immediately. Changing providers keeps the permissions you confirmed for each one. Changing accounts replaces access for that provider alone. An existing run keeps its original owner, provider and Git repository. Restore that combination and its access to resume follow-up.

**Disable pull requests** removes this project's access across all providers. If the saved permission does not apply to the current account or repository, choose **Remove saved access**. Both actions leave **Incoming requests** unchanged. Those links control which sources can start work.

An organization owner or server administrator chooses the organization's provider. The server administrator chooses for projects outside organizations. On a personal computer they share your choice. Other project members can see the provider and status without account details.

Every checkout supplies its own Git remote. For example, `git@host.example:acme/app.git` and `https://host.example/acme/app.git` identify the same repository. A different host or path requires confirmation for that repository. Remove any `forge.repo` entry. Yunta rejects repository overrides. For a remote named `upstream` instead of `origin`, set `forge.remote: upstream` in YAML. It takes a Git alias, never a URL or path. Use one push destination for the same repository or a local bare mirror. [Git push and fetch](../guides/configure.md#take-a-fix-to-a-pull-request) use separate credentials.

Enable pull requests for the project name the run uses. A web run in the daemon’s default project uses `default`. The CLI can register the same folder under another name. Confirm both names if both need access. Exactly one active connection must cover the project and repository. A connection restricted to individual users cannot authorize unattended checks. Yunta checks access before publishing a branch and for each connector operation. If the daemon cannot look up the project, background checks and deadlines wait for a later round. `yunta sync` reports the lookup error.

A project can opt out with `forge: { connector: null }`. It cannot name a provider. For projects outside organizations, an explicit `forge.connector` in trusted configuration fixes the provider or turns it off. Remove that key to manage the choice in Settings. A daemon that listens for remote clients ignores personal configuration. An organization’s own selection takes precedence over host and personal choices.

### Common `.yunta/config.yaml` keys

```yaml
version: 1
project:
  base: main
agent_profiles:
  builder: { provider: codex }
  auditor: { provider: claude, model: sonnet, effort: adaptive }
assignments:
  reviewer: auditor
commands:
  test: { cmd: "sh tests/retry.sh" }
workspace:
  test_paths: ["tests/**"]
  branch:
    template: "fix/${work_item.key?}-${slug(work_item.title)}"
limits:
  judgment_timeout: 10m
  cost_per_run: $25
  downstream_cost: $4
```

Use `yunta settings list` to find the owner. Specify one of `--personal`, `--server-defaults` or `--organization ID` as `<owner>`. For example, if Acme has an `auditor` profile, `yunta settings set --organization acme assignments.reviewer auditor --dry-run` previews the assignment and the projects it affects. Omit `--dry-run` to apply it. `yunta settings unset --organization acme assignments.reviewer` removes that shared assignment.

Use `yunta config set assignments.reviewer auditor` for a project exception. `yunta config unset assignments.reviewer` restores [role resolution](language.md#workflow-roles-and-agent-profiles). Add `--scope person` to edit the private file on a local connection.

### Limit keys

Each limit has a key for its cost and one for its tokens. Write either, both or none. With both, the first one reached stops. No key has a default: leave both out for no limit. [How limits work](../guides/costs-and-limits.md#set-a-limit)

| Key | What it limits |
| --- | --- |
| `limits.cost_per_run`, `limits.tokens_per_run` | One run. The lower of this and the limit of the workflow holds, and what a person sets for one run replaces both. |
| `limits.cost_per_session`, `limits.tokens_per_session` | One session of an agent. The lower of this and the limit of its step holds. |
| `limits.downstream_cost`, `limits.downstream_tokens` | What a plan leaves of the run's limit for what comes after it, such as a review. |
| `side_chat.cost_per_day`, `side_chat.tokens_per_day` | The questions of one person in the last 24 hours, in all runs. |

- **Amounts:** a cost is `$25`, `25` or `0.50`, with up to six decimals. Tokens are `600000`, `600,000`, `600K`, `1.5M` or `1.5B`. Quote an amount with a comma inside `{ }`. Zero is refused.
- **Layers:** the lowest amount of all layers holds, for each key. For `downstream_*` it is the highest.
- **`limits.strict_budget`** (default `false`) refuses to start a run that has a limit of cost or tokens, because no provider stops exactly at one. One layer that says `true` decides for all.

### Price keys

`prices` says what your models cost. A project file cannot set it. A change applies from the next request, and a run keeps the prices it was charged at. [Where prices come from](../guides/costs-and-limits.md#where-the-price-comes-from)

| Key | Default | Meaning |
| --- | --- | --- |
| `prices.source` | the public list | `off` downloads nothing. An `https` address downloads your own list, in the format of LiteLLM. |
| `prices.models.<name>.input` | required | Dollars for a million tokens of new input. |
| `prices.models.<name>.output` | required | Dollars for a million tokens of output, reasoning included. |
| `prices.models.<name>.cache_read` | as `input` | Dollars for a million tokens read from the cache. |
| `prices.models.<name>.cache_write` | as `input` | Dollars for a million tokens written to the cache. |
| `prices.models.<name>.cache_write_1h` | as `cache_write` | The same for what the cache keeps one hour. |

- **`<name>`** is an exact ID, the start of several IDs, or a family. An exact ID wins, then the longest start, then the family.
- **Layers:** when the machine or the organization sets anything under `prices`, the whole `prices` of the person is left out.

### Side chat keys

`side_chat` sets whether questions about a run are answered and what they may cost. No run freezes these keys, so a change applies to the next question.

| Key | Default | Meaning |
| --- | --- | --- |
| `side_chat.enabled` | `true` | Whether questions are answered. A layer that says `false` decides for every layer under it. |
| `side_chat.agent_profile` | the provider the run already uses, on its light choice | The name of the agent profile that answers. A project file cannot set it, because it would send what a run holds to a provider of its choice. |
| `side_chat.cost_per_day`, `side_chat.tokens_per_day` | no limit | What one person may use on questions in any 24 hours, in all runs. At the limit, only the answer to that person stops. Deleting a run gives nothing back. A lower layer can only lower it. |

### Pick the models of one run

`--model` picks a model for one run and leaves your configuration as it is. `yunta run` takes it as many times as you need, and `yunta resume <run-id>` and `yunta decide <run-id> retry` take it once. A pick is one text:

```text
[<where>=][<provider>/]<model>[:<effort>]
```

| Part | What it says | Examples |
| --- | --- | --- |
| `<where>` | A step by path, a workflow role after `@`, or a role or reviewer within a step. Leave it out for every step | `implement=`, `delivery/fix=`, `@builder=`, `review-thorough@reviewer-alt=` |
| `<provider>` | The provider that runs the model. Leave it out when only one lists it | `claude/`, `codex/` |
| `<model>` | An ID, a family for its newest version, as `yunta provider models` prints them, or `auto` for the model the provider runs by default | `claude-opus-5-6`, `opus`, `codex/auto` |
| `<effort>` | One of the levels the model has, or `default` for its own. Leave it out to keep the profile’s effort when available | `:high`, `:xhigh` |

```sh
yunta run yunta/fix 'Cap the retry backoff' --model opus:high
yunta run yunta/fragua 'Cap the retry backoff' --model opus --model review-direct=codex/gpt-6.3-astra:high --preflight
yunta resume <run-id> --model codex/gpt-6.3-astra
yunta decide <run-id> retry --model opus:high
```

- **The closest pick wins.** Yunta checks a reviewer within a step, a role within a step, a step, a role, then the whole run. If a step lists the same role twice, use `review@review-2=` to select only the second reviewer of a step named `review`.
- If `reviewer` uses the profile `auditor`, write `--model @reviewer=opus`. Other roles assigned to `auditor` keep their models.
- **Reviewers that must differ** keep their own models under a pick for every step, and the command says so. Name their step to change them.
- **On a live run** a pick without `<where>` is for the session that stopped, and reaches the sessions the run has yet to open ([go on with another model](../guides/recovery.md#go-on-with-another-model)).
- **A wrong pick starts nothing.** The refusal says what to write: the steps the workflow has, the levels the model has, or the provider when two list the same model. A misspelled level is refused with the ones the model has.
- **`--agent-profile PATH=PROFILE`** selects a configured agent profile and its fallbacks directly, bypassing role resolution for that step. Use `--agent-profile default=PROFILE` for steps that inherit the workflow’s default role. A `--model` pick can change the selected profile’s model. To change a single reviewer in a step with several roles, use `--model STEP@ROLE=MODEL`.

### Model lists

Yunta asks each installed Claude Code, Codex, and Antigravity for its own models, their effort levels, and the model a session runs by default. It starts the CLI in the box a session gets and never sends a model turn. Antigravity also reaches `www.googleapis.com` for this question alone, to check the account. `yunta provider models` prints the lists, and `yunta provider models --refresh` asks every CLI again first.

- **When a CLI is asked:** a screen that offers models asks again when a list is more than 5 minutes old or the CLI was upgraded, and after a failure waits 30 seconds. A run start asks only for a list it needs that is missing or more than a day old. A CLI has 15 seconds to answer, and `yunta run` says whom it waits for.
- **What is kept:** the last list of each provider stays in `<data_dir>/model-lists.json` (mode `0600`) across daemon restarts. It names models and nothing of your account. A CLI that fails keeps its last list, with a note that says why.
- **Overridden launches:** a provider with a `command:`, or one to which the project layer adds `env` or `hosts`, is asked only when a person looks for new models on the daemon's machine, so opening a project starts nothing that project chose.
- **Agents and gateways:** a custom `acp:` agent, and a CLI behind Yunta's built-in gateway, list no models. The ones their sessions run appear instead.
- **Remote callers:** opening a screen of models makes the server ask a CLI only for an administrator of the whole server. Other callers read the lists it has.

## Key environment variables

| Variable | Scope | Purpose |
| --- | --- | --- |
| `YUNTA_HOME` | Client & local daemon | Redirects local socket, personal config, credentials, and default data directory together |
| `YUNTA_DATA_DIR` | Daemon | Overrides the SQLite database, blobs, worktrees, and logs directory |
| `YUNTA_SOCKET` / `YUNTA_SERVER` / `YUNTA_TOKEN` | Clients | Connection target and bearer credential |
| `YUNTA_CA_CERT` / `YUNTA_CLIENT_IDENTITY_PEM` | Client-side processes | Enterprise CA bundle trusted on top of the system's roots, and mTLS client identity. The daemon reads `network.ca_bundle` instead |
| `YUNTA_ORG_CONFIG` | Daemon | Explicit path to the organization configuration layer |
| `YUNTA_LOG` | Daemon | Structured JSON log filter for `<data_dir>/logs/daemon.log*` |
| `YUNTA_RELEASES_URL` | **Settings → Connectors** and `yunta bridge install` | Mirror containing the release archives under `<url>/v<version>/`. Use HTTPS, loopback HTTP or a local URL such as `file:///opt/yunta/releases`. The standalone CLI also reads `checksums.txt`. Settings requires independent [release verification](../guides/connector-administration.md#verify-an-installation). |
| `YUNTA_CONNECTOR_CATALOG` | Daemon | Absolute path to the [operator-approved packages](../guides/connector-administration.md#approve-private-packages). Omit for the built-in catalog. |
| `YUNTA_CONNECTOR_TRUST` | Daemon | Absolute path to a protected file of archive digests, distributed separately from the mirror. |
| `YUNTA_CONNECTOR_GH` | Daemon | Absolute path to the trusted GitHub CLI for attestation verification when no pin file is configured. |
| `YUNTA_CONNECTOR_STORES` | Daemon | Absolute path to the private [credential store configuration](../guides/connector-administration.md#configure-the-store). Each organization uses its own entry. |
| `YUNTA_PUBLIC_URL` | Daemon and bridges | Public HTTPS origin used for connector consent and links back to Yunta. Set it before starting a local daemon behind a proxy. |
| `YUNTA_NO_BROWSER` | `yunta open` | Print the loopback login URL without opening a browser |
| `YUNTA_WEB_DIST` | Development daemon | Serve an unpacked web bundle directory |

[Workflow language reference](language.md) · [Protocol and exit codes](protocol.md) · [Configure a repository](../guides/configure.md)
