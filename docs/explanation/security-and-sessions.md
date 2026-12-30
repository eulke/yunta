# Sandbox and provider sessions

Yunta runs every coding agent CLI inside an operating-system sandbox (`sandbox-exec` on macOS and `bubblewrap` on Linux) unless a machine administrator explicitly configures `sandbox: external` inside an outer VM or container. There is no silent fallback to unconfined execution.

## Who holds what a step may write

In the [backoff workflow](../guides/writing-workflows.md), the `fix` agent has `scope: ["src/**"]`. Three parts hold what it writes, and each one covers what the others cannot:

| Part | What it holds | When |
| --- | --- | --- |
| **The OS sandbox** | Every process of the agent writes only in the worktree of the run, except in its protected paths. It does not know the `scope`. | At each write |
| **The policy broker** | The file tools of the agent write only in the `scope`. It does not see what a command writes. | Before each write |
| **The audit** | All the changes of the step are in the `scope`, whatever made them. Otherwise the step does not pass: the agent puts them back, or says why it needs them with `go_outside_plan`. | When the step ends |

So a command of the agent can change a file in `tests/`, and that change never leaves the step. Yunta runs `retry-tests` after it, in a separate process with a box of its own.

To close files for the OS sandbox too, name them in `.yunta/config.yaml`:

```yaml
version: 1
judges: ["tests/**"]
```

- **`judges`** are the files that judge the work. Only a plan with a step about one of them opens it, after you approve that file.
- **`permissions.paths.deny`** closes any other path, and a plan that asks for it is refused.
- **`.git`, `.yunta/`, `AGENTS.md` and `CLAUDE.md`** are always closed, and so are the [settings of your tools](#the-settings-of-your-tools) that the `scope` does not name. An `AGENTS.md` or a `CLAUDE.md` beneath the root is closed to a plan and to what a step asks for. The `scope` of a step of your workflow opens it.

## Confinement model

Every confined session receives a declarative confinement specification enforced across seven layers:

| Layer | Guarantee |
| --- | --- |
| **Filesystem writes** | Deny-by-default outside the session worktree, scratch directory, and pre-created provider state paths. Protected paths (`.git`, `.yunta/`, judges, specs, provider configs/skills, and the [settings of your tools](#the-settings-of-your-tools)) are carved back out read-only, ancestor directories resist `rename` bypasses, absent protected paths use ephemeral read-only placeholders (`<data_dir>/bwrap-markers`), and pre-session audits reject protected hardlinks (`nlink > 1`) and escaping symlinks. A file the CLI replaces by renaming a temporary sibling over it (Claude Code's `~/.claude.json`) opens only that file and its temporary siblings on macOS Seatbelt, so nothing else in its directory can be created, renamed over, or deleted; Linux `bwrap` cannot let that rename land without opening the whole directory, so there the CLI writes the file in place. A writable root never becomes a link the next launch follows: the Seatbelt profile refuses a symbolic link at each writable root's own path, and under `bwrap` an existing root is a mount point the session cannot rename or remove, while a missing one stays read-only. |
| **Private home** | `$HOME` is unreadable by default, and so are the temporary directories that every program shares; each session has its own. A path the box hides answers that it does not exist; on Linux, one in a directory that the box sees answers that it cannot be opened. Only minimal declared `readable` paths (provider binaries, detected toolchains like `~/.cargo`, `~/go`, `~/.npm`, `~/.cache/uv`, `~/.local/bin`, and macOS Keychain unless the person's login is withheld) are allowed back in, ordered by path depth so deeper credential denies (`~/.m2/settings.xml`, `~/.gradle/gradle.properties`) always win. The folder git works from in the project is allowed back in too: its `.git`, or where a `.git` file leads, as in a linked worktree (`git worktree add`), a submodule or a repository made with `--separate-git-dir`. A command reads the history there and changes nothing. No file of another checkout opens with it. Some people keep the checkouts of a bare repository inside its folder: when that folder is not called `.git`, whatever in it is not git's stays hidden, except what somebody adds while the box runs. The commands find [a home of their own](#the-home-of-the-tools). |
| **Egress proxy & loopback gateways** | Direct outbound network access is blocked. HTTP/HTTPS traffic flows through an authenticated per-session proxy (`403` unlisted hosts, `407` unauthenticated, `:443`/`:80` for public destinations unless explicitly allowed, and cloud metadata/unspecified IP ranges unconditionally denied even on private endpoints). Local loopback provider gateways (`localhost`, `127.0.0.1`, `[::1]`) pin to their exact port on macOS Seatbelt and bridge into Linux `--unshare-net` via a `0600` Unix socket (`yunta sandbox-helper --loopback-forward <PORT>=<SOCK>`), while external private gateways cannot DNS-rebind to host loopback. A step that declares [`localhost`](../reference/language.md#what-a-step-reaches-network) also starts servers on this machine and connects to them, not to those you have running. |
| **Socket isolation** | Only explicitly allowlisted Unix sockets (such as the per-session MCP bridge socket and Compose service forwarders) and the ones the box makes in its own directories are reachable, because the program behind any other acts from outside the box. The [threat model](../../SECURITY.md#linux-bwrap) says what stays in reach on Linux. |
| **Processes & system services** | A box sees and signals only its own processes, and opens only the terminals it makes. On macOS the profile is closed: it opens the few services that common tools need, and none that starts a program, sends an event to an application, or mounts a disk from outside the box. The [threat model](../../SECURITY.md#macos-sandbox-exec) lists what stays open. On Linux inside a container, a box also reads the names and arguments of the processes that the `/proc` of the container shows, unless the container [leaves it uncovered](../guides/organizations.md#rootless-container-deployment). |
| **Fresh environment & redaction** | Child processes start with a minimal environment, hermetic Git config (`commit.gpgsign=false`), non-secret `env.pass`, and proxy credentials. Streaming redaction scrubs configured secrets, gateway keys, worker tokens, proxy passwords, and policy regexes across voice output, stderr tails, tool activity, and JUnit XML reports. |
| **Watchdogs & cleanup** | Each child leads a session and a process group of its own, under idle timeout, wall-clock timeout, RSS ceiling, and process-count limits. On timeout or drop, Yunta sends `SIGTERM`, escalates to `SIGKILL`, sweeps surviving processes that carry the launch's mark in `YUNTA_SESSION`, and closes the egress proxy. The mark is a digest of the daemon's data directory followed by the launch's name, so two daemons on one machine never sweep or count each other's processes. A daemon that crashes sweeps nothing: on Linux `--die-with-parent` ends each box with it, and on macOS the processes its launches started keep running until you end them. |

## The settings of your tools

An editor runs the tasks of the folder it opens, a coding agent starts its hooks and its servers, and a shell loads its variables. What a step writes in those files runs later as you, outside any box and before you read the change. So a wide `scope` such as `**` or `tree` does not include them:

- **What is closed:** the settings of editors, coding agents, shells and Git, such as `.vscode/`, `.claude/`, `.mcp.json`, `.envrc` or `.gitmodules`, in any directory of the project and in any letter case. A run shows those at the root of your project among its protected paths.
- **How a step gets one:** a pattern of its `scope` says the name, and opens what it matches. `scope: ["src/**", ".vscode/**"]` opens the one at the root, and not `web/.vscode/`. In braces, each choice counts by itself: `{.vscode,src}/**` does not open `src/.vscode/`. A step of a plan about one of them does so.
- **What an agent does when it meets one:** it asks with `go_outside_plan`, and the request waits for you. A place that says the name in `permissions.outside_plan: { go_on_in: [.vscode/**] }` answers for you.
- **Who holds it:** the box, for those at the root of the project, and an audit for the rest, when the step ends and again after its checks. On Linux the box holds the ones your project has, and the audit finds a new one.
- **What stays in reach:** one below the root that Git ignores. It never reaches your branch, and it is in the worktree of the run while that exists, so look before you open that directory in an editor.

## The home of the tools

The box hides the person's home, and nearly every tool writes in it: a cache, a history, a lock. So the commands of a box find a home of their own.

- **It is new for each launch.** It holds nothing but what the box may read of the person's, and it goes when the process ends. What an agent leaves there never reaches the checks that judge its work.
- **The tools of the person are in it.** Each folder and file that `permissions.read.allow` opens is where its tool looks for it, so a check finds the toolchains, and the dependencies already downloaded. So is a socket that `permissions.system.allow` opens.
- **The person's stays as it was.** A package manager that writes in its folder writes in a copy, or in a layer over the folder on Linux, and what it adds goes with the home.
- **The CLI of an agent keeps the person's home,** where its login is. Only the commands it runs get the other one. Claude Code, Codex and Antigravity can tell the two apart. An agent that you connect with `acp` cannot, so on macOS its commands look for the person's home, where they read what is open and write nothing.

Some tools need more on macOS, where a home is at another path each time and a sandbox starts fewer programs:

| Tool | What happens | What to do |
| --- | --- | --- |
| Cargo | It reads the crates of the person, and cannot add one | Seed `CARGO_HOME` as a [private tool cache](#private-tool-caches) |
| pnpm | It refuses to change a `node_modules` that it installed from another home | Run it with `CI=true`, which installs it again |
| Swift | It compiles the modules of the system again in each launch, which takes minutes with the Command Line Tools and no Xcode. A package also starts a sandbox of its own, and macOS puts none inside another | Keep the modules in the project and leave out that sandbox: `CLANG_MODULE_CACHE_PATH="$PWD/.build/modules" swift test --disable-sandbox` |
| `pkill`, `pgrep` | They ask for the arguments of every program of yours, and stop | `killall NAME` ends what the command started, and `killall -s NAME` lists it |
| `ps`, `top` | They run as another user, and macOS starts no such program in a sandbox | `killall -s NAME`, or `lsof -c NAME` for what a program has open |

## What a box says when it refuses

A program that meets a limit of its box prints `Operation not permitted`, or that a file does not exist, and both look like a fault of the code. So Yunta says what the box closes, below the output of a command that failed:

```text
--- sandbox ---
The sandbox closes this to the command. It may not be why the command failed.
- A connection to `crates.io`. `network` of the step or the command opens hosts.
- A server on port 3000. `network: [localhost]` opens the ports of this machine.
```

- **Where you read it:** in the output of a check, a criterion or a `command` step, which the agent also gets, and in `yunta doctor --box`.
- **What it knows:** the hosts that the proxy did not open, and what the output names beside the words of a refusal: a path, a port, the address of another machine. On macOS it adds what the log of the system says of that box, such as a service or a signal. Only an account that administers the machine can read that log.
- **What it does not tell:** whether something is at a hidden path.
- **What an agent knows before:** its session starts with the rules of its box: where it writes, what it reaches and what a refusal looks like. The commands it runs by itself print no explanation.

## What a box uses of your machine

A box connects to no other program of your machine and writes to none of its devices. Some projects need one: tests that start containers, a build that asks the Nix daemon, a model on the GPU of a Mac, a board on a serial port. `permissions.system.allow` opens what you name to every box:

```yaml
permissions:
  system:
    allow:
      - /var/run/docker.sock          # the Unix socket of a program
      - /dev/cu.usbserial-10          # a device
      - com.apple.MTLCompilerService  # a service of macOS
      - AGXDeviceUserClient           # a driver of macOS
```

The last two are what the GPU of a Mac takes.

- **Which name to write:** the one a command shows when the box refuses it. A `*` at the end stands for any ending, because some programs put their process number in the name: `com.example.app.*`. On Linux only paths count.
- **Who writes it:** you, in your own configuration, or whoever runs the machine or the organization. When a layer above has a list, yours opens nothing outside it. A project cannot set this key.
- **What the box loses:** what you open acts from outside the box, with your rights. A step that reaches Docker can start a container that sees every file of yours, and then the box holds nothing back. Open only what the work needs. The receipt of a run says which of its sessions had something open.

## Private tool caches

Operators can seed dependency caches under `<data_dir>/cache-templates`, where each child directory names an environment variable (for example `PIP_CACHE_DIR`, `XDG_CACHE_HOME`, or `CARGO_HOME`):

- Each agent and command gets a fresh writable copy in its scratch directory (consecutive commands on the same checkout preserve path and timestamps for incremental builds; concurrent commands get isolated copies) and cleans up on release.
- Delivery and proof checks run on clean checkouts and never inherit files from an agent's working directory.

> [!WARNING]
> Every project served by a daemon can read `<data_dir>/cache-templates`. Store only public dependency data there—never credentials, private source code, or executable hooks. Yunta rejects symlinked template roots, hardlinks, and special files.

## Persistent provider drivers

Yunta communicates with three persistent bidirectional provider CLIs over stdio through a single runtime interface:

| Provider | Wire protocol | Minimal API hosts | Native skill delivery | Loopback IPC |
| --- | --- | --- | --- | --- |
| Claude Code (`claude`) | `stream-json` (`--permission-prompt-tool stdio`) | `api.anthropic.com`, `console.anthropic.com`, `platform.claude.com` | `--plugin-dir` | `false` |
| OpenAI Codex (`codex`) | JSON-RPC 2.0 `app-server --stdio` | `chatgpt.com`, `api.openai.com`, `auth.openai.com` | `skills/extraRoots/set` | `false` |
| Antigravity (`agy`) | ACP JSON-RPC 2.0 (`agy acp --include-default-customizations=false`) | `daily-cloudcode-pa.googleapis.com`, `oauth2.googleapis.com`, `cloudcode-pa.googleapis.com` | `--add-dir` (`.agents/skills/`) | `true` |

### Shared driver invariants

- **Closed-on-doubt permission gating:** Write and command tool requests pass through canonical path validation, glob scope checks, protected-path denials, and rejection of sandbox escalations. `permissions.commands.allow` enforces a strict single-command allowlist (rejecting chaining, pipes, redirections, substitutions, and untrusted local wrappers); `permissions.commands.deny` provides fail-closed defense-in-depth alongside OS confinement.
- **Confirmed write evidence:** File write records append only after a clean, non-error tool completion.
- **Zero ACP escape surface:** The ACP driver advertises empty client capabilities (`fs` and `terminal` disabled) and refuses server-initiated filesystem or terminal calls.
- **Session MCP bridge:** `yunta session-bridge --socket <path>` bridges confined stdio MCP calls over one allowlisted Unix socket. Under `loads: run`, Claude Code also gets `--strict-mcp-config`, so it starts that bridge and no MCP server of the person or the repository.
- **Failure classification & interruption:** Account quota exhaustion, transient rate limits, auth refusals, and requests flagged as unsafe are classified separately so fallback chains act accurately; interrupting a turn cancels only that turn and leaves the session usable. When no fallback remains, the node fails with the account's cause, and its failure decision asks the person to retry, apply an updated agent profile, or stop; no workflow route retries it.
- **Flagged requests:** When an agent profile has a fallback, its Claude Code session starts with `CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK=1` in its environment, so Claude Code ends the turn instead of answering a flagged request with another of its models. When a CLI moves to another model for a flagged request all the same, or to one the organization does not allow, Yunta interrupts the turn and gives that session nothing more: it shows none of what follows, approves no file or command its CLI asks for, and refuses its calls to Yunta's tools under the rule `session-over`. The log says which model it was in the `cause` of the lost session, and no answer or receipt names it as one that answered. The safety controls of every provider stay on: the fallback is another model a person listed, and its provider judges the request with its own.
- **Provider gateway isolation:** Gateway-bound Claude sessions strip `CLAUDE_CODE_USE_*` cloud switches, pin `--setting-sources` (`""` under `loads: run`, `"user"` under `loads: person` to exclude repository `.claude/` overrides), isolate `.claude.json`/`.claude/backups` when the provider's secrets carry its credential, and, under `loads: person` or when the credential is the person's own login, append an ephemeral `0600` `--settings` file after the provider's own `command` arguments. That file carries the gateway's environment, because a settings file overrides the process environment, and it is removed when the process ends or the session closes, and at the next daemon start when a crash left one. Under `loads: run` with the credential in the provider's secrets no settings file loads, so the process environment alone carries the gateway. Gateway-bound Codex sessions pin TOML-escaped `-c model_provider` overrides after the provider's own `command` arguments and verify `modelProvider` on `thread/resume`.
- **Credential from the provider's secrets:** When a provider's declared secret lands in one of its CLI's credential variables (Claude Code: `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`; Codex: `OPENAI_API_KEY`), that secret is the session's credential and the person's own login is never offered. The macOS Keychain, `~/.claude/.credentials.json`, `~/.claude.json`, `~/.claude/backups`, and `~/.codex/auth.json` stay hidden and write-protected, with or without a gateway. A secret in any other variable is passed and leaves the CLI's own login in place. A lower layer cannot re-point a secret that a higher layer's gateway-bound provider names.
- **Live host configuration at every launch:** A run freezes what the work is, never how this machine reaches a provider. Each session, command, judge, and environment seed resolves gateways, provider profiles, secret sources, CA bundles, the upstream proxy, `env.pass`, and the read and system permissions from the live trusted layers over the project file the run started with (`project_config_blob`), under the caller scope that started the run and the active organization policy. Rotated credentials and certificates reach the next launch; live edits to repository `.yunta/config.yaml` never do. A run a remote caller started never reads the person layer. A host configuration that no longer resolves, or a declared secret the layers no longer give, fails the launch with its diagnostic and fix instead of running with part of one. The event log holds no host value, so remote `run.events` has none to redact.
- **A Codex home per conversation:** Under `loads: run`, a Codex session runs with `CODEX_HOME` pointed at a home Yunta builds for its conversation under the data directory; a fresh session starts a new one. Its `config.toml` projects only allowlisted enterprise workspace and login keys (and those only with the person's login) and disables `hooks`, `apps`, `plugins`, `remote_plugin`, `memories`, and `remote_control`. `config.toml`, `.env`, `AGENTS.md`, `AGENTS.override.md`, `hooks.json`, and the `hooks`, `rules`, `plugins`, `memories`, and `agents` directories in the home are read-only, so a session cannot plant what Codex loads at the conversation's next launch; Codex still writes its sessions, state, and system skills there. The [threat model](../../SECURITY.md#codex-codex_home-isolation-and-rotating-oauth-credentials) says how the home shares the person's login and what stays unreadable.
- **Codex logins that refuse a launch:** A login kept in the operating system's keyring, and a login file the sandbox cannot let Codex replace or that is not Codex's own file in `~/.codex`, refuse the launch before it starts. The [recovery table](../guides/recovery.md#quick-symptom-table) gives each issue's fix, and the [threat model](../../SECURITY.md#codex-codex_home-isolation-and-rotating-oauth-credentials) says what each refusal protects.
- **Discovery and probes launch like a session:** Model discovery and the provider probe take the launch a session of the same provider gets, with the CLI's state read-only, and `box.run --provider` takes only that launch's network. The [threat model](../../SECURITY.md#codex-codex_home-isolation-and-rotating-oauth-credentials) says what each may read and write.

## Questions about a run

A person can ask about a run at any moment (`yunta ask`), and what answers cannot touch the run. Each question gets a session of its own, which is closed when the answer ends:

- **Its box:** It reads a scratch directory that is removed with it, the run's own worktree while that exists, its CLI's program and login, and what the operating system runs from. On macOS that includes [three places under `/var`](../../SECURITY.md#other-user-secrets-by-location), which the `git` and `python3` of macOS read to find their programs. Everything else on the machine is unreadable, whatever `permissions.read` says: the project, the other runs, the daemon's data, the person's home, and every other disk. An entry of `permissions.read.allow` counts only when the CLI's program is inside it. The scratch directory and the login the CLI refreshes are all it can write.
- **Its tools:** Claude Code starts with `--tools Read,Glob,Grep`, `--strict-mcp-config`, and `--no-session-persistence`, and the policy broker refuses it any read outside the scratch directory and the worktree, its own login included. Codex has no tool that only reads a file: it runs commands, and a command reads the login too. So its thread, ephemeral and in a home inside the scratch directory, starts with no tool of its own and runs none. It asks the daemon, which opens text files of those same two places and follows no link out of them. This takes Codex 0.179 or later, and an older one does not answer. Neither gets a Yunta tool server.
- **Who reads the conversation:** Only the person who asked. The browser, `yunta tui` and the CLI on the daemon's own machine are one person. On a server, each account has its own. An administrator sees that somebody asked and not what. Whoever can open the daemon's data or a backup of it can read every question.
- **Where the conversation stays:** Only in the daemon's store, under the run and the person who asked, until the run is deleted or pruned. A CLI that cannot be kept from saving a copy where an agent reads it does not answer: Antigravity keeps every conversation, so a run on it needs `side_chat.agent_profile` to name an agent profile that uses another provider.
- **What the run says is data:** The request, the plan, the agents' words, the output of a check, and the changed files reach the session quoted. Whatever one of them asks for, the session can only write text, and a source in an answer counts only when the daemon wrote it in the question.
- **What it costs:** What a question uses counts for the person who asked and never for the run. [`side_chat.cost_per_day` and `side_chat.tokens_per_day`](../guides/costs-and-limits.md#set-a-limit) limit what each person uses in 24 hours, and none is set until somebody sets it. At the limit, the answer under way stops. Nobody can ask while the project is at the limit of its organization.

No event, audit entry, or notification carries the words of a question. The audit log says that somebody asked.

## What agents say

Yunta keeps what each agent of a run writes and each tool it calls, so every screen shows a run from its start, and a question about it can quote them.

- **Who reads it:** Whoever may read the run, through `run.voice` or a screen.
- **What is hidden:** The secrets that the configuration declares, the credentials of the gateway and the proxy, and what the policy's patterns match are replaced before the words are written. A secret that Yunta does not know stays in the text.
- **How long it stays:** Until the run is deleted or pruned. A backup holds it. The event log and the receipt do not, so a rebuild leaves it as it is and a verified receipt says nothing about it.
- **What can be lost:** The words of a turn are written once a second, and a daemon that is killed loses about the last second.

## Automated contract suites

- `SandboxContract` ([sandbox_contract.rs](../../crates/sandbox/tests/sandbox_contract.rs)) tests filesystem, private-home, hardlink, egress-proxy, socket, and cleanup guarantees with negative controls on macOS Seatbelt, Linux `bubblewrap`, and unprivileged containers.
- `DriverContract` ([driver_contract.rs](../../crates/testkit/tests/driver_contract.rs)) exercises all three drivers inside the real OS sandbox against compiled doubles (`fake-claude`, `fake-codex`, `fake-acp`).
- The personal-content tests ([personal_content.rs](../../crates/testkit/tests/personal_content.rs)) plant the person's instructions, settings, and skills in a temporary home where each real CLI loads them, run a one-node workflow through the engine and the real sandbox with each double, and require that a `loads: run` session loads none of them and a `loads: person` session loads all of them, under the `private-home` and `open` read modes.
- `yunta provider probe <id>` proves a provider's launch without spending tokens, under the launch a session of that provider gets: see [Probe a provider's launch](../guides/recovery.md#probe-a-providers-launch) for what it shows and the [threat model](../../SECURITY.md#codex-codex_home-isolation-and-rotating-oauth-credentials) for what it runs and where.
- The [canary workflow](../../.github/workflows/canary.yml) launches the newest Claude Code and Codex through the built `yunta`, confined, with one turn each (`yunta provider probe <id> --turn`), nightly and before every release, where the repository holds their API key secrets.
- On a workstation, `cargo xtask canary --provider <claude|codex|antigravity>` verifies live multi-turn sessions, bridge tools, and proxy traffic against installed CLIs, and `--bench <N>` measures session startup.

[Read the threat model](../../SECURITY.md) · [Troubleshoot a blocked session](../guides/recovery.md)
