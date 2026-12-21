# Configure a repository for real changes

Start with a Git repository that has an initial base commit. Decide which runner role executes each job, which test command proves a change works, and how pull requests publish.

## Install Yunta

On macOS or Linux, install with Homebrew or the checksum-verified installer script:

```sh
brew install eulke/tap/yunta
```

```sh
curl -fsSL https://raw.githubusercontent.com/eulke/yunta/main/install.sh | sh
```

- Set `YUNTA_INSTALL_WORKER=1` with the installer to include the standalone `yunta-worker` binary.
- For Windows clients, desktop bundles, checksums, and schemas, see [release downloads](https://github.com/eulke/yunta/releases) and the [compatibility matrix](../compatibility.md). Windows clients connect to a [Unix team server](server.md).
- To verify container images (see [rootless container requirements](organizations.md#rootless-container-deployment) before running confined sessions in containers):

```sh
docker run --rm ghcr.io/eulke/yunta:latest --version
docker run --rm ghcr.io/eulke/yunta-worker:latest --version
```

## Initialize the project

From the repository root, preview what Yunta detects before writing files:

```sh
yunta init --dry-run
yunta init
yunta list
```

Initialization creates `.yunta/config.yaml` and installs the starter pack (`yunta/fix` and `yunta/review`). If you want to test a local decision without a provider first, follow the [5-minute quickstart](../tutorial.md).

## Connect a provider and a real test

Install and authenticate a [supported provider CLI](../compatibility.md#provider-cli-version-matrix) on the execution host. Open `.yunta/config.yaml` (or **Settings → Project** in the browser) and merge your runner roles and test command:

```yaml config=project
version: 1
runners:
  builder: { provider: codex }
  reviewer: { provider: codex }
commands:
  test: { cmd: "sh tests/retry.sh" }
```

A **runner** names a logical role (`builder`, `reviewer`) so workflows stay portable across models. Omitting `model` tracks the provider's automatic default; see [runner configuration](../reference/language.md#runner-configuration-model-and-effort) for explicit pins, `effort: adaptive`, and fallback chains.

### Routing through a local or corporate gateway

When your environment routes Claude Code, Codex, or ACP sessions through a local loopback proxy or corporate gateway, declare it in `~/.yunta/config.yaml` (personal scope) or an organization/machine layer—never in repository `.yunta/config.yaml`:

```yaml
version: 1
gateways:
  corp:
    url: "http://127.0.0.1:18787"
    access: private
    ca_bundle: "/etc/ssl/certs/corp-ca.pem"
    direct_egress: false
providers:
  claude:
    cli: claude
    gateway: corp
```

Under `loads: person`, gateway-bound Claude profiles pass `--setting-sources user` so untrusted repository `.claude/` settings cannot override gateway routing while personal settings, enterprise managed settings, and Yunta tools stay active. Verify reachability inside the real OS sandbox (without injecting secrets) before starting a run:

```sh
yunta doctor --box --provider claude -- /usr/bin/nc -vz -w 2 127.0.0.1 18787
```

> [!WARNING]
> Check the generated `commands.test` entry. When a repository has no recognized build manifest, `yunta init` can emit `true`, which always passes. Replace it with your real test command (such as `cargo test` or `npm test`) and verify it fails on a broken change before relying on it.

## Check readiness

Verify configuration, sandbox support, provider availability, and workflow validity before starting a session:

```sh
yunta check --config
yunta doctor
yunta provider status
yunta provider models
yunta check yunta/fix
```

| Symptom | First action |
| --- | --- |
| Project not initialized | Run `yunta init` at the repository root that owns the workflow. |
| No provider available | Check `PATH` visible to the daemon and provider CLI sign-in. (`yunta doctor` can exit `1` even when command-only runs work.) |
| Sandbox unavailable | Review [OS confinement prerequisites](../explanation/security-and-sessions.md). |
| Gateway unavailable or denied | Confirm the gateway is listening, test `yunta doctor --box --provider <id> -- <cmd>`, and check `yunta check --config` for policy errors. |
| Unknown runner or command | Match workflow `runner:` and `run:` names to keys under `runners:` and `commands:`. |
| Wrong base commit or dirty tree | Check `project.base` and `git status`; pass `--base <ref>` or `--with-changes` explicitly when intended. |

## Take a fix to a pull request

For GitHub delivery, verify the `origin` remote (or `forge.repo`), push access, and daemon credentials (`GITHUB_TOKEN` or `GH_TOKEN` in the daemon environment—keep tokens out of project `.yunta/config.yaml`):

- **Safe remote Git transport:** Yunta resolves the default base branch and allowed merge methods from GitHub, disables HTTP redirects (`http.followRedirects=false`) so bearer tokens cannot leak, runs pushes and fetches hook-free, and authenticates HTTPS via a host-filtered ephemeral `0600` `GIT_ASKPASS` helper (or forwards `SSH_AUTH_SOCK` / `GIT_SSH_COMMAND` for SSH).
- **Non-destructive re-pushes:** Updates to an existing PR branch use `--force-with-lease` pinned to the last SHA Yunta pushed, stopping rather than overwriting external commits.

Start the starter fix workflow with explicit human approval:

```sh
yunta run yunta/fix 'Cap webhook retry backoff at 30 seconds' --ask always
```

Inspect the waiting decision before resolving. At the `ship` gate, `revise` routes back to `fix`, `local` keeps the verified commit on a local branch, and `ship` pushes and opens the pull request:

```sh
yunta decide <run-id> --json
yunta decide <run-id> ship
yunta status <run-id> --json
```

Verify the receipt (`yunta verify <run-id> --json`) once finished. For workflows waiting on an external forge gate, run `yunta sync <run-id>` to refresh status.

[Choose a workflow from the gallery](../gallery.md) · [Start runs from GitHub, Jira, or Slack](bridges.md) · [CLI and config reference](../reference/cli-and-config.md)
