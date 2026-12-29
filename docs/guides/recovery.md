# Recover a run or workspace

Check `yunta status <run-id> --json` before taking recovery actions. A **waiting** run needs a decision, a **stopped** run can usually resume over its intact worktree, and a **closed** run retains its audit history while releasing its worktree.

## Quick symptom table

| Symptom | First step |
| --- | --- |
| Cannot connect locally | Run `yunta daemon status` and inspect `<data_dir>/logs/daemon.log*`. |
| `An internal daemon error occurred` with `fault_id` | Retry the operation; if it persists, search `<data_dir>/logs/daemon.log*` for the matching `fault_id` (`flt_...`). |
| Schema or projection blocks startup | Run `yunta migrate --check`, back up the store, then `yunta migrate --apply`. |
| Preflight, `yunta provider status`, or a failure decision reports `protected_symlink_escape` | A file the provider must not change (such as `~/.claude/settings.json`) is a symbolic link inside a directory the CLI writes, which the sandbox cannot keep read-only. Replace the link with a regular copy of the file it points to. |
| Session fails on a symlinked protected path in the repository | The link leads out of the repository. Replace it with a regular copy. A link to another file of the repository, such as `CLAUDE.md` to `AGENTS.md`, works. |
| A step is refused for `protected-paths` on a file such as `.vscode/tasks.json` or `.mcp.json` | A wide `scope` does not include [the settings of your tools](../explanation/security-and-sessions.md#the-settings-of-your-tools). Name the file in the `scope` of the step. |
| Preflight, `yunta check --config`, or a failure decision reports `read_deny_hides_provider_path` | Remove or narrow the `permissions.read.deny` entry that hides the provider's binary, toolchain directory (including `~/.codex/packages`), or the login it uses. An entry may use `*` only in its last component; a layer with any other pattern does not parse, and the diagnostic names the entry. |
| Preflight, `yunta provider status`, or a failure decision reports `codex_login_in_keyring` | Codex keeps its login in the operating system's keyring, which no confined session reaches. Set `cli_auth_credentials_store = "file"` in `~/.codex/config.toml` and run `codex login`, give the provider a secret in `OPENAI_API_KEY`, or set `providers.<id>.loads: person`. |
| Preflight, `yunta provider status`, or a failure decision reports `login_file_not_shareable` | On Linux, `bwrap` cannot let Codex replace `~/.codex/auth.json` when it refreshes the login, so a Codex session under `loads: run` cannot use that login. Give the provider a secret in `OPENAI_API_KEY`, or set `providers.<id>.loads: person`, which runs Codex in your own `~/.codex`. |
| The side chat or `yunta ask` reports `codex_login_in_keyring` or `login_file_not_shareable` | A question never runs in your own `~/.codex`, so `loads: person` does not help it. Give the provider a secret in `OPENAI_API_KEY`, or name a runner of Claude Code in [`side_chat.runner`](configure.md#set-up-the-side-chat). |
| Preflight, `yunta provider status`, or a failure decision reports `login_file_outside_cli_home`, `login_file_hard_linked`, or `login_file_not_writable` | `~/.codex/auth.json` must be Codex's own writable file with one name, directly in `~/.codex`. Replace a link to a file elsewhere with the file itself (or link `~/.codex` as a whole), remove the file's other hard links, or make it writable by the account Yunta runs as. Or give the provider a secret in `OPENAI_API_KEY`, which links no login. |
| Preflight, `yunta provider status`, or a failure decision reports `login_lock_not_regular` | Remove the lock the issue names (`~/.codex/auth.lock` or `~/.codex/auth.json.lock`); Codex creates it again as a regular file. |
| Preflight, `yunta provider status`, or a failure decision reports `codex_config_unreadable` | Make `~/.codex/config.toml` a readable UTF-8 TOML file within the size Yunta reads, or remove it, which means Codex's default login store. |
| Preflight, a provider probe, or a failure decision reports `machine_base_url_undeclared` | This machine's managed settings send the CLI's model traffic to a base URL the launch does not open. A launch opens its gateway's origin (a declared gateway or Yunta's built-in one) and, on the port the egress proxy lets the scheme use (443 for `https`, 80 for `http`), each host the provider opens: its CLI's own hosts while no gateway serves it, and `providers.<id>.hosts`. A host that only `network.hosts` names does not count. Declare the URL as the provider's gateway, as the fix shows, with `access: private` for a loopback or private address. When Yunta's built-in gateway serves that CLI it takes the place of a declared gateway, and the fix says so: point the managed setting at the built-in gateway or remove it; or add the URL's host to `providers.<id>.hosts`, which the fix offers for a public URL on that port; or run the server without its built-in gateway, with neither `--gateway-upstream` nor `YUNTA_GATEWAY_UPSTREAM`, and then declare the gateway. |
| Preflight, a provider probe, or a failure decision reports `machine_base_url_unusable` | This machine's managed settings impose a base URL Yunta cannot open. Ask the administrator to set it to an `http://` or `https://` URL with no user name, password, or query, then declare a gateway that opens it. |
| The output of a command ends in `--- sandbox ---` | The sandbox refused what the lines below name, and each says what opens it. [How Yunta knows](../explanation/security-and-sessions.md#what-a-box-says-when-it-refuses) |
| A runner's account runs out of quota or refuses its credential | The run waits on the node's failure decision. Restore access and answer `retry`, or change the runner in your configuration and answer `rebind` (see [Change a live run](#change-a-live-run)). |
| `The run reached its limit` | Answer with the amount to add, or stop the run ([when a run reaches its limit](costs-and-limits.md#when-a-run-reaches-its-limit)). |
| `The project reached its daily limit` or `monthly limit` | Wait for the time the message gives, or ask an administrator to raise the [limit of the organization](organizations.md#limit-what-projects-spend). Then resume the runs you still want. |
| A file is refused with `is not read: write …` | The key has another name. Write what the message says in its place. |
| Gate waits on review | Run `yunta decide <run-id>` (resuming does not answer an open gate). |
| Old runs consume disk space | Preview cleanup with `yunta prune --dry-run` and `yunta gc --dry-run`. |

## Restart or install the local daemon

The local daemon listens on a `0600` Unix socket (`~/.yunta/daemon.sock` by default), coordinates exclusive kernel locks (`<socket>.lock`, `<data_dir>/yunta.db.lock`), and auto-starts on demand with a `15m` idle-exit window when a client connects. An auto-started daemon runs in a process group of its own, so `Ctrl+C` on the command that started it ends that command, never the daemon or the runs it drives.

```sh
yunta daemon status
yunta daemon restart
yunta daemon stop
yunta daemon install
yunta daemon install --apply
yunta daemon install --uninstall
```

- **`yunta daemon restart`** stops live sessions gracefully, releases active Compose/Kubernetes stacks, checkpoints SQLite WAL without emitting `run_stopped`, sweeps orphaned Compose resources, and resumes interrupted runs on their owning projects.
- **`yunta daemon install`** generates a `launchd` plist (macOS) or `systemd` user unit (Linux) setting `YUNTA_SUPERVISED=1` and logging to `<data_dir>/logs/service.log`. Use `--apply` to install and start immediately, or `--uninstall` to remove it.
- Supervised, remote (`--listen`), or shared-storage starts exit non-zero (`1`) if another daemon holds `<socket>.lock`; plain local `yunta daemon start` stays idempotent.

## Storage migrations and Maintenance Mode

Both SQLite and PostgreSQL run checksummed forward-only migrations and fail closed on tampered checksums or newer schema versions:

```sh
yunta migrate --check
yunta migrate --apply
yunta migrate --offline --check
yunta migrate --offline --apply
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --check
yunta migrate --postgres-url "$YUNTA_POSTGRES_URL" --apply
```

- **What happens by itself:** A daemon with a local SQLite store upgrades it when it starts. It first writes a copy beside the database, such as `yunta.pre-migrate-13.db`, that only your account can read.
- **What waits for you:** A local store with more than 50,000 events, and every PostgreSQL store, ask for `yunta migrate --apply`. For PostgreSQL, stop every server first. One that finds older data does not start and changes nothing.
- **Local Maintenance Mode:** If a local SQLite daemon detects repairable schema drift, a large pending projection rebuild, or an orphaned `policy_state` row after key rotation, it enters Maintenance Mode with zero open SQLite handles. Diagnostic and migration commands (`yunta doctor`, `yunta diagnose`, `yunta open`, `yunta migrate`) stay available while new runs return `unavailable` (`migration_required`).
- **Safe apply:** `yunta migrate --apply` creates a `0600` `VACUUM INTO` backup, verifies `PRAGMA integrity_check` (rolling back on error), and transitions back to normal operation without dropping active browser sessions.
- **Offline & PostgreSQL:** `--offline --check` reads strictly read-only without starting a daemon; PostgreSQL migrations serialize under `pg_advisory_lock`.
- **Runs of an earlier release:** [CHANGELOG.md](../../CHANGELOG.md) says under **What you change** what a release does with them. A run recorded before Yunta kept prices shows its tokens and no cost, and its receipt does not verify.

## Rebuild projections from the event log

If a crash interrupts writes, rebuild derived tables (`runs`, `run_snapshots`, `decisions`, and run `object_refs`) deterministically from the immutable event log. What agents said and what people asked about a run are records of their own: a rebuild leaves them as they are, and a backup holds them.

```sh
yunta doctor --rebuild
```

## Resume, close, delete, and prune runs

Every run command accepts either a full 26-character ULID or any unique trailing suffix of 4–26 characters (ambiguous suffixes fail closed listing all matches). Runs stopped by a person or a limit remain resumable over their existing worktree and local branch:

```sh
yunta stop <run-id>
yunta grant <run-id> '$10'
yunta resume <run-id>
```

`yunta grant <run-id> '$10'` raises what the run may cost, and `yunta grant <run-id> 10M` the tokens it may use ([limits of a run](costs-and-limits.md#raise-a-limit-before-a-run-reaches-it)). To raise a limit and go on in one command, use `yunta resume <run-id> --grant '$10'`.

`yunta resume <run-id>` starts the step the run stopped on again, on the first model its runner asks for. Add `--model codex/gpt-6.3-astra` to [go on with another model](#go-on-with-another-model), or `--runner <name>` to give that step to another runner of your configuration. Use one or the other. The command follows the run until it settles, as `yunta run` does, and `Ctrl+C` stops following while the run goes on. Either way the worktree stays as it is, and the steps of a plan that are done stay done.

- **Who has the step:** A runner you name with `--runner` keeps the step until it finishes or you name another one, through a retry, a plain `yunta resume` and a restart of the daemon. Only its own fallbacks come after it, never the ones of the runner it replaced.
- **Its versions:** The runner and its fallbacks go with the versions the run fixed when it started. A run that lacks one, because the provider had not listed its models by then, asks for the list, takes the version it says now and keeps it. The name of a provider, `--runner codex`, runs its default the same way.
- **Checks:** The runner and its fallbacks pass the checks a start makes: the gateways, the models your organization allows, a version for each rule (`models_not_listed`) and the levels of its list. A refusal changes nothing in the run and says what to do instead.
- **Steps with several reviewers:** `--runner` is refused with `runner_for_reviewers`, because each reviewer has a runner of its own. Pick a model for one of them, as `--model review@logic=codex/gpt-6.3-astra`.
- **Runs with no step halfway:** `--runner` is refused with `runner_without_step` when the run waits at a gate or before a step, because no step is there to take. Pick a model for the step to come, as `--model build=codex/gpt-6.3-astra`.

A run at work goes on as it is: `yunta resume` records nothing in it, and is refused (`run_not_stopped`) when it names another model or runner. Stop the run first.

### Multiple open decisions and binary Git conflicts

- **Multiple open decisions:** Each answer resolves one decision. The box of the run then shows the next one, and `yunta decide <run-id> --json` lists those still open. A question about one step of a plan holds that step and those that depend on it, and [the others go on](../reference/language.md#when-each-step-of-a-plan-starts).
- **A decision that a stop left open:** You can answer it before or after you resume the run. The answer does not resume it.
- **Unresolved Git index conflicts:** When Git cannot write inline conflict markers (such as binary additions or edit/delete conflicts), inspect `git status` inside the worktree of that step under `<data_dir>/worktrees`, resolve and stage with `git add` or `git rm`, leave the commit to Yunta, and run `yunta resume <run-id>`.

### Native session resume vs. Handover Digest

A step goes on with work that was cut in two cases: you answered what its session asked, or the daemon restarted while it worked. A step of a plan whose agent had already said that it was done is checked and closed, and its agent does not run again. Any other goes on where the work was, with the model that was at work, also when that one had taken over from another. When the session was lost because its model could not go on, the next fallback takes it, and with no fallback left the step fails and asks you. If that session had asked you something, nobody takes it before you answer, and the next one opens with your answer. Any other start of a step, such as a retry, a resume or a route back to it, begins with the first model its runner asks for.

- **In the same conversation:** Yunta resumes the provider natively through its `resume_handle` and delivers a concise turn: your answer, or that Yunta restarted. A reviewer in a step with several starts a new conversation instead, because what it read before the restart can have changed.
- **In a new one:** If native resume is unavailable or fails on the first turn, Yunta records `capability_degraded` (`capability: "resume"`) and opens a fresh confined session over the intact worktree.
- **What a new one reads:** A session in a conversation of its own, whether the same model opens it or another one takes over, gets the step's instructions, your answers and a deterministic Handover Digest: the changes so far, the checks that passed and failed, the notes still owed an answer, and what you told the sessions before it while they worked.

### Ending and reclaiming runs

```sh
yunta close <run-id>
yunta delete <run-id>
yunta delete <run-id> --force
yunta prune --dry-run
yunta prune --finished --apply
yunta gc --dry-run
yunta gc
```

- `close` stops active sessions and drops the worktree while keeping the audit record (`yunta list --runs --all`).
- `delete` and `prune` remove finalized/closed runs (or stopped runs with `--force`); on remote servers they require `admin`, write a protocol audit entry, and are refused if `immutable_run_retention: true` is active.
- `gc` sweeps unreferenced worktrees and blobs while protecting leased worktrees, active `judge-*` trees, and any worktree where `git status` fails.

## Change a live run

A run keeps the configuration it started with. When a node stops at a limit, or its runner's account stops answering, the run waits on a decision that carries the adjustment, and the log records each adjustment with the person who decided it.

### Go on with another model

A step whose session fails waits on a decision that names the model the session was using. `retry` runs it again as it was, or with another model a person picks: an exact version, with the effort levels that version has. A stopped run resumes with another model the same way, and so does a run you stopped in the middle of a session.

```sh
yunta decide <run-id> retry --model codex/gpt-6.3-astra
yunta resume <run-id> --model opus:high
```

`yunta status <run-id>` prints the command with a model that can run, and `yunta provider models` lists the others. A model is written as [`[<provider>/]<model>[:<effort>]`](../reference/cli-and-config.md#pick-the-models-of-one-run). The web app, the desktop app and the terminal UI offer the same list in the box of the run.

- **What it covers:** A pick is for the runner of the session that stopped, in the sessions the run has yet to open. When the step asks its reviewers to differ, it is for that one reviewer in this run. A review that finished stays as it was.
- **What Yunta proposes:** The same model while it can still run, or the first one that can. It never proposes a model its provider refused in this run, one that did not take a flagged request of that step, nor a provider that ran out of quota within the last hour. You can still pick those.
- **While the question is open:** Stopping the run does not answer it. A resume goes back to the question, so the model of that step goes with `retry`. One for a runner (`--model @builder=opus`) goes with either.
- **Checks:** The pick passes the checks a start makes: the provider can launch, the organization allows the model, and reviewers that must not share a model or a provider still differ from the ones that finished. A refusal changes nothing in the run and says what to pick instead. What a start only warns about, such as a model its provider does not list, is said before the run goes on.
- **What stays:** The configuration and what takes over from the runner stay as the run started with them. A later pick for the same session wins over an earlier one, and `rebind` drops the picks of the runners it changes.

### Rebind a runner after an account failure

A runner whose account runs out of quota, or refuses its credential or its model, with nothing left in its `fallback` list, fails its node. So does one whose model does not take a request flagged as unsafe when its CLI has no other model for it, and one whose CLI moved to a model your organization does not allow. The failure decision offers `retry` and `stop`. No `on_failure` route or automatic retry takes the failure, because a retry meets the same refusal. When you change the runner in your configuration after the failure, the decision shows what changed and offers `rebind` too:

```text
Claude Code ran out of quota
The builder step was using Opus 5.6, and builder has no fallback. Wait and retry, or go on with another model.
  Your .yunta/config.yaml changed since this run started:
    runners.builder  Latest Opus on Claude Code -> GPT 6.3 Astra on Codex
  1. Retry as it was (retry)
  2. Apply the new runner from here (rebind)
  3. Stop run (stop)
```

`yunta decide <run-id> rebind` reads your configuration again, applies the definition it gives now to the failed node's runner and to each runner of its fallback chain, records one `runner_rebound` event per runner, and retries the node. A model you add to the list of a runner is part of its definition, so it takes over from there on, at the version it stands for then. A runner you add to the list keeps the version the run has of it, or takes the one listed now when the run has none.

- **What the answer prints:** Each runner the engine recorded, `from -> to`, read from the run's log. When its list changed, both sides say what takes over: `Latest Opus · High · if it can't run: the run stops -> Latest Opus · High · if it can't run: Latest GPT Astra · High`. A configuration edited again after the decision showed it prints what was applied, not what was shown.
- **Checks:** A new definition must pass the checks a start makes, and is refused in the same words: the organization policy, the gateways, a version for each rule, the names and the levels of its list, and reviewers that must differ. Its provider and those of the models in its list must be ones the run's start knew. The checks read the run as `rebind` leaves it, so a new definition that replaces a model the policy forbids repairs the run. With nothing to apply, or a definition the checks refuse, the decision says why instead of offering `rebind`, and stays open. A provider that has not listed its models is no reason for that: the answer asks it first, and is refused with `models_not_listed` when it gives no list.
- **Other changes:** When other keys or the workflow changed too, the decision lists them. A live run keeps what it started with, and a new run takes them. Replay reads the recorded definitions, never your files.
- **Limits:** The decision names only the runners the failed node reaches through its fallbacks, so a change to another runner is neither shown nor applied. In a step of a call that the run started with `--runner <call>/<step>=<runner>`, that is the runner you gave it. Its heading names the file that defines the first runner that changed, even when two files changed runners. A node that names no runner takes the run's first runner by name, so a fallback that `rebind` adds under a name that sorts first becomes the runner of those nodes.
- **Edits in another window:** The web app, the desktop app and `yunta tui` read the decision again when you come back to their window, so an edit made elsewhere shows there. [What each option does](web.md#answer-a-failure-or-a-limit)

### Raise another limit

A step can also stop at a limit of time, memory, processes or disk, and the whole run at its limit of visits. The run then waits on a decision that proposes an amount:

```text
The run reached its limit of visits. 4 visits, at the run's limit of 4: 1 to fetch and 3 to clean
  1. Grant the run 1 more visit (grant)
  2. Stop run (stop)
```

`yunta decide <run-id> grant` grants what the decision proposes, and `--text 2` another amount. To raise a limit before a step reaches it, name it with `--cap`:

```sh
yunta grant <run-id> 10m --cap wall_time --node sort
yunta grant <run-id> '$2' --cap session_cost --node sort
yunta grant <run-id> 2 --cap visits --preview
```

- **Limits you can name:** `cost`, `tokens` and `visits` of the run, and `session_cost`, `session_tokens`, `wall_time`, `memory`, `processes` and `disk` of a step. `--node` names the step. Without it, the grant raises the limit at every step.
- **Amounts:** Write what your configuration takes for the same limit: `$2`, `600K`, a whole number of visits or processes, a time such as `10m` or `'1h 30m'`, or a size such as `512MiB`. A time or a size needs its unit, except that a bare number of memory or disk is bytes.
- **What is proposed:** A quarter of the limit, and at least what lets the step go on.
- **What the answer says:** The grant that was recorded, such as `Granted the run 2 more visits`.
- **Only limits that exist:** A grant adds to a limit and never sets one. Where there is none, it is refused with `grant_no_limit`.
- **The organization's limit holds:** A run with a limit of $20 under one of $25 is offered at most `$5` more. A larger amount is refused, and at the organization's limit nothing can be granted.

## Live backups, restore, and diagnostics

Take a live backup (`VACUUM INTO` on SQLite or `pg_dump --format=custom` on PostgreSQL, plus `objects/`, optional `signing.key`, and SHA-256 `manifest.json`) while runs continue, then restore offline once the daemon stops:

```sh
yunta backup /path/to/backup.tar.gz
yunta daemon stop
yunta restore /path/to/backup.tar.gz
```

> [!WARNING]
> Always stop the daemon before running `yunta restore`. Restore acquires exclusive socket and database locks, validates every SHA-256 checksum and `PRAGMA integrity_check` inside a private staging directory (rejecting path traversal, symlinks, and unlisted entries), cleans stale `-wal`/`-shm` sidecars, and atomically swaps `yunta.db`, `signing.key`, and `objects/`.

A backup also holds what each person asked in the side chat of a run and what they were told. No method of the daemon shows one person's questions to another, but whoever can open the backup can read them.

Export a redacted diagnostic bundle for bug reports or incident triage:

```sh
yunta diagnose --output /path/to/diagnose.tar.gz
```

## Probe a provider's launch

See how one provider would launch on this machine and prove each step without spending tokens or changing host state:

```sh
yunta provider probe codex
yunta provider probe claude --loads person
```

- **What it shows:** The CLI and its version, what this machine's managed settings impose on it, and the plan part by part (home, credential, route, trust).
- **What it proves:** The CLI starts inside the sandbox; the login is found, or the organization's credential helper works in the box a session gets, with the session's network; the CLI's handshake answers; and each host it reaches answers through the session's exit with a trusted certificate. Each problem and each failed step carries its fix.
- **Exit code:** `0` when the provider is ready, `1` when it is not, with the answer on standard error, as every command that exits non-zero prints it. `--turn` also sends one turn, which spends tokens.
- **On a screen:** In `yunta tui`, press `p` on a provider in Providers (`7`). The desktop app and the web app offer **Probe** on each provider's card. None of them sends a turn.
- **A refused launch:** When a problem refuses the launch, the probe shows the problems and what the machine imposes, and proves no step. It still says when the CLI does not start inside the sandbox.
- **`yunta doctor`:** It gives one line per provider, with the provider's verdict and its first problem, and points here. It exits `0` while one provider's CLI is installed, even when another provider cannot launch.

## Probe the OS confinement box directly

Run any command inside the exact sandbox profile a project session receives:

```sh
yunta doctor --box -- env
```

When the command fails, it also shows what the sandbox refused.

[How replay works](../concepts.md#deterministic-replay-and-receipts) · [Shared storage](metrics-rag-and-learning.md) · [OS confinement details](../explanation/security-and-sessions.md)
