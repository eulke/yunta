# CLI and configuration reference

Every `yunta` subcommand calls the daemon over JSON-RPC 2.0. Pass `--json` for structured payloads or `--tsv` for headerless tab-separated rows.

## Global flags

| Flag | Environment variable | Purpose |
| --- | --- | --- |
| `--json` | — | Print raw protocol JSON views instead of formatted terminal output |
| `--tsv` | — | Print headerless tab-separated records with zero ANSI escape sequences |
| `--color <auto\|always\|never>` | `NO_COLOR` | Control ANSI terminal color output |
| `--glyphs <auto\|unicode\|ascii>` | `YUNTA_GLYPHS` | Select Unicode or 7-bit ASCII boxes and sparklines |
| `--socket <path>` | `YUNTA_SOCKET` | Connect to a specific local Unix daemon socket |
| `--server <url>` | `YUNTA_SERVER` | Connect to a remote HTTPS team server |
| `--token <token>` | `YUNTA_TOKEN` | Authenticate to a remote server with a bearer token |
| `--no-tui` | `YUNTA_NO_TUI` | Stay in plain CLI mode instead of launching the full-screen TUI |

## Core workflow and run commands

| Command | What it does |
| --- | --- |
| `yunta init [--dry-run] [--force]` | Detect providers and tests, create `.yunta/config.yaml`, and install the starter pack |
| `yunta list [--runs] [--all]` | List available workflows, or active and finished runs with `--runs --all` |
| `yunta new <name> [--shape <shape>]` | Scaffold a new workflow YAML file (`one-node`, `tasks`, etc.) |
| `yunta show <workflow>` | Inspect a workflow's declared inputs, gates, and revision |
| `yunta check <workflow> [--profile untrusted-safe]` | Validate workflow references, routes, permissions, and expressions statically |
| `yunta check --config [path] [--scope project\|person]` | Validate configuration YAML layers without starting a run |
| `yunta graph <workflow\|--run <id>> [--format mermaid]` | Render a workflow dependency graph (`diagram`, `mermaid`, `dot`, `json`) |
| `yunta run <workflow> [request]` | Start a run and follow it until it finishes, stops, or waits for a decision (`--input KEY=VAL`, `--gate GATE=OPT`, `--ask always`, `--base REF`, `--with-changes`, `--model PICK`, `--runner PATH=RUNNER`, `--follows RUN` to [start after a stopped or finished run](../guides/cli.md#follow-a-finished-run)); it follows from the start's answer, given as soon as the run exists, so a terminal shows the run's progress while its nodes run, and `Ctrl+C` stops following (exit `130`) while the daemon drives the run on; `--detach` prints that answer, usually `running`, and returns. Unless `--json` or `--tsv` is set, the command asks the preflight first, with `--detach` too, to report warnings and, in a terminal, the model of each step. A start can warn of what that check did not know, as when it is the first to ask a provider for its models, and those warnings print on stderr before the command follows the run. `--json` keeps them in `warnings`. A followed run the engine failed to drive and stopped exits `1` in every output mode; the run's text view names the stop (`engine fault`) and `--json` carries `stop_reason` |
| `yunta status <run-id> [--follow] [--node <path>]` | Show run status, live map, or a specific node; `--follow` waits until the run settles and exits as `yunta run` and `yunta resume` do: `3` when it waits for a decision, `1` when the engine failed to drive it |
| `yunta read <run-id> [--step <node>\|--plan] [--visit <n>]` | Read a run from top to bottom: what was asked, what each agent did, the plans, checks, decisions and the change. `--step` reads what the agents of one step said and did in its last visit, and `--plan` the plan the run follows with its proofs. `--visit` reads an earlier visit of the step, or the plan written in it, counted from 1 |
| `yunta changes <run-id> [path]` | List the files a run changed with how many lines each, or show the changed lines of one file |
| `yunta ask <run-id> [question]` | Ask what a run is doing, why, or what comes next, without touching it. The answer grows on a terminal and names what it read. Ctrl-C stops it and exits `130`, and an answer that failed exits `1`. Without a question, show what you asked before and what you could ask |
| `yunta decide <run-id> [option]` | Inspect a waiting gate, attach inline notes (`--note PART TEXT`), or resolve an option (`--text`). With an option, the notes are recorded with the answer or not at all, and the command says where the text and each note go. `retry --model PICK` repeats a failed step with another model. What a start would warn about in that model, or in the runners `rebind` applies, prints on stderr before the run goes on (with `--json` it is in the answer). In a terminal the command returns once the answer is recorded; when its output goes elsewhere, it follows the run until it settles, and exits `1` when the engine failed to drive it |
| `yunta say <run-id> [message] [--interrupt]` | Steer or interrupt a live provider session |
| `yunta open [run-id]` | Open the local web workspace (or a specific run) in a browser |
| `yunta tui` | Open the interactive Ratatui terminal workspace |
| `yunta mcp` | Run the control MCP server over stdio for Claude Code, Codex, or another MCP client |

## Lifecycle, receipts, and recovery commands

| Command | What it does |
| --- | --- |
| `yunta receipt <run-id>` | Print the recorded evidence receipt for a run |
| `yunta verify <run-id> \| --queue-item <id>` | Verify receipt integrity against recorded events without re-running code |
| `yunta events <run-id>` / `yunta events --public --reader <name>` | Inspect raw run events or poll the public event stream (`yunta events ack <reader> <cursor>`) |
| `yunta stop <run-id>` | Pause a live run |
| `yunta resume <run-id> [--model PICK \| --runner <name>]` | Resume a stopped run over its intact worktree, with another model or another configured runner when you say so. It prints on stderr what a start would warn about in either, then follows the run as `yunta run` does, with the same `Ctrl+C` and exit codes, and says the model the run goes on with. `--json` prints `run` as it settled, `model` and `warnings` |
| `yunta grant <run-id> <amount> [--cap <cap>] [--node <path>]` | Raise a cap on a live or stopped run: `tokens` (the default, the run's budget, which takes no node), `session_tokens`, `wall_time`, `visits`, `memory`, `processes`, or `disk`, at the node `--node` names or, without it, at every node. The amount takes the notation the configuration takes for that limit (`20000`, `10m`, `512MiB`) |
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
| `yunta provider <list\|status\|models\|probe>` | Inspect installed provider CLIs, allowed hosts, and what each runner stands for, list the models of each provider (`models [--refresh]`), or show how a provider would launch and prove each step (`probe <id> [--loads run\|person] [--turn]`) |
| `yunta run <workflow> --preflight` | Check the exact target, inputs, issues and the model of each step without starting |
| `yunta config get <key>` | Inspect a dotted key in one layer and its effective value when available |
| `yunta config set <key> <value> [--literal] [--dry-run]` | Set a JSON value or plain text. Use `--literal` to keep JSON-looking text as a string |
| `yunta config unset <key> [--dry-run]` | Remove the local override. Field commands use project scope by default and accept `--project NAME` or local `--scope person` |
| `yunta config [show\|save <file>]` | View merged configuration or save with compare-and-swap validation |
| `yunta policy [status\|save <file>]` | Inspect or update signed organization policy ceilings |
| `yunta schedule <list\|set\|fire\|remove>` | Manage restart-idempotent UTC cron schedules |
| `yunta webhook <list\|set\|remove>` | Manage HMAC-SHA256 signed outbound webhooks |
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

Yunta merges up to four YAML layers from highest trust to lowest. Lower layers can tighten ceilings (shorter timeouts, narrower host allowlists) and never widen upper ceilings:

1. **Machine layer** — host-wide defaults set by the operator (such as `sandbox: external` inside a dedicated VM or corporate `network.upstream_proxy`).
2. **Organization layer** (`<data_dir>/org-config.yaml` or `YUNTA_ORG_CONFIG`) — signed policy ceilings, `providers_allow`, `models_allow`, and spend limits. An entry of `models_allow` is `[<provider>/]<family, ID or *>`, where what stands before the first slash is always the provider ([allow models](../guides/organizations.md#allow-models)).
3. **Person layer** (`~/.yunta/config.yaml`, mode `0600`) — developer runner preferences, personal credentials, and forge tokens.
4. **Project layer** (`.yunta/config.yaml`, committed in Git) — shared `runners`, `commands`, `workspace` paths/templates, and project-narrowed limits.

> [!WARNING]
> Project-scope `.yunta/config.yaml` is untrusted repository content. Yunta rejects `pricing:`, `providers.<id>.gateway`, `providers.<id>.loads`, `secrets:` source bindings (`env`, `file`, `exec`), `forge.token`, `network.upstream_proxy`, `network.ca_bundle`, `side_chat.runner`, `permissions.system`, `sandbox: external`, and `knowledge.sources` with `kind: local` inside project YAML fail-closed.

### Common `.yunta/config.yaml` keys

```yaml
version: 1
project:
  base: main
runners:
  builder: { provider: codex }
  reviewer: { provider: claude, model: sonnet, effort: adaptive }
commands:
  test: { cmd: "sh tests/retry.sh" }
workspace:
  test_paths: ["tests/**"]
  branch:
    template: "fix/${work_item.key?}-${slug(work_item.title)}"
limits:
  judgment_timeout: 10m
  downstream_tokens: 100000
```

### Side chat keys

`side_chat` sets whether questions about a run are answered and what they may cost. No run freezes these keys, so a change applies to the next question.

| Key | Default | Meaning |
| --- | --- | --- |
| `side_chat.enabled` | `true` | Whether questions are answered. A layer that says `false` decides for every layer under it. |
| `side_chat.runner` | the provider the run already uses, on its light choice | The runner that answers. A project file cannot set it, because it would send what a run holds to a provider of its choice. |
| `side_chat.weighted_tokens_per_day` | `1000000` | What one person may spend on questions in any 24 hours, in all runs. A question counts as 60,000, or as what is left of the day, until its cost is known. It keeps that count when the provider never tells the cost. Deleting a run gives nothing back. A lower layer can only reduce the ceiling. `0` sets none. |

### Pick the models of one run

`--model` picks a model for one run and leaves your configuration as it is. `yunta run` takes it as many times as you need, and `yunta resume <run-id>` and `yunta decide <run-id> retry` take it once. A pick is one text:

```text
[<where>=][<provider>/]<model>[:<effort>]
```

| Part | What it says | Examples |
| --- | --- | --- |
| `<where>` | A step by its path, a runner after `@`, or a runner in a step. Leave it out for every step | `implement=`, `delivery/fix=`, `@builder=`, `review-thorough@reviewer-alt=` |
| `<provider>` | The provider that runs the model. Leave it out when only one lists it | `claude/`, `codex/` |
| `<model>` | An ID, a family for its newest version, as `yunta provider models` prints them, or `auto` for the model the provider runs by default | `claude-opus-5-6`, `opus`, `codex/auto` |
| `<effort>` | One of the levels the model has, or `default` for its own. Leave it out to keep the runner's | `:high`, `:xhigh` |

```sh
yunta run yunta/fix 'Cap the retry backoff' --model opus:high
yunta run yunta/fragua 'Cap the retry backoff' --model opus --model review-direct=codex/gpt-6.3-astra:high --preflight
yunta resume <run-id> --model codex/gpt-6.3-astra
yunta decide <run-id> retry --model opus:high
```

- **The closest pick wins:** one reviewer of a step, then a runner in a step, then a step, then a runner, then every step.
- **Reviewers that must differ** keep their own models under a pick for every step, and the command says so. Name their step to change them.
- **On a live run** a pick without `<where>` is for the session that stopped, and reaches the sessions the run has yet to open ([go on with another model](../guides/recovery.md#go-on-with-another-model)).
- **A wrong pick starts nothing.** The refusal says what to write: the steps the workflow has, the levels the model has, or the provider when two list the same model. A misspelled level is refused with the ones the model has.
- **`--runner PATH=RUNNER`** gives a step another configured runner, with its fallbacks (`--runner default=RUNNER` for the steps that name none). A `--model` applies over it.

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
| `YUNTA_RELEASES_URL` | `yunta bridge install` | Where a copy of the files of every release is, for a computer that does not reach GitHub: `<url>/v<version>/<file>`. It has to use HTTPS, unless it is on the same computer |
| `YUNTA_NO_BROWSER` | `yunta open` | Print the loopback login URL without opening a browser |
| `YUNTA_WEB_DIST` | Development daemon | Serve an unpacked web bundle directory |

[Workflow language reference](language.md) · [Protocol and exit codes](protocol.md) · [Configure a repository](../guides/configure.md)
