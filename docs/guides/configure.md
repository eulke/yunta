# Set up a repository for real changes

Start with a Git repository that has a base commit. Decide which agent can edit it, what test proves a change works and who can publish a pull request.

## Install Yunta

On macOS or Linux, choose Homebrew or the installer. The installer verifies the downloaded archive against its SHA-256 checksum.

```sh
brew install eulke/tap/yunta
```

```sh
curl -fsSL https://raw.githubusercontent.com/eulke/yunta/main/install.sh | sh
```

Set `YUNTA_INSTALL_WORKER=1` on the installer process to include the standalone worker. For Windows clients, desktop archives, checksums and schemas, see the [release downloads](https://github.com/eulke/yunta/releases) and [compatibility guide](../compatibility.md). Windows clients connect to a [Unix team server](server.md).

To inspect the container binaries, run the following commands. To run sessions in a container, check the [runtime requirements](organizations.md#rootless-container-deployment).

```sh
docker run --rm ghcr.io/eulke/yunta:latest --version
docker run --rm ghcr.io/eulke/yunta-worker:latest --version
```

## Initialize the project

From the repository root, preview the files before writing them. Skip initialization if the project already has a configuration.

```sh
yunta init --dry-run
yunta init
yunta list
```

Look for the starter workflows. If you just want to try a local decision, use the [command-only tutorial](../tutorial.md).

## Connect a provider and a real test

Install and authenticate a [supported provider CLI](../compatibility.md) on the machine that runs the session. Open `.yunta/config.yaml` or **Settings → Project** in the browser. Keep the generated roles you use. Merge the relevant keys into your existing configuration.

This minimal example uses Codex for the starter roles and the [shipping exercise](writing-workflows.md). For another project, replace the shell command with the suite you actually run, such as `cargo test`.

```yaml config=project
version: 1
runners:
  builder: { provider: codex }
  reviewer: { provider: codex }
commands:
  test: { cmd: "sh tests/shipping.sh" }
```

A **runner** names a job so a workflow can ask for `builder` without naming a particular model. Omitting `model` lets the provider select its default. [Runner configuration](../reference/language.md#runner-configuration-model-and-effort) covers model pins, effort and fallback.

### Corporate TLS root CAs and upstream proxies

When a corporate TLS-inspecting proxy or internal certificate authority signs outbound HTTPS connections, configure `network.ca_bundle` and `network.upstream_proxy` in machine (`/etc/yunta/config.yaml`), organization, or personal (`~/.yunta/config.yaml`) config—never in repository `.yunta/config.yaml`:

```yaml
version: 1
network:
  upstream_proxy: "http://proxy.corp.internal:8080"
  ca_bundle: "/etc/ssl/certs/corp-root-ca.pem"
```

`network.ca_bundle` is the one trust store of everything Yunta runs, and one bundle holds every root you trust, including the root of a corporate gateway. Each holds the system's roots plus the bundle's:

- **Every process Yunta launches:** Yunta stages the corporate PEM (`corp-ca.pem`) and a combined OS-root plus corporate bundle (`ca-bundle.pem`) read-only (`0444`) inside each session directory and exports `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `CARGO_HTTP_CAINFO`, and `CODEX_CA_CERTIFICATE` across agent sessions, model discovery, `yunta doctor --box` and `--provider`, networked command judges, closing checks, and environment seed commands. Each launch reads the bundle its live trusted layers name, so a rotated bundle reaches the next launch.
- **Every TLS client of the daemon:** knowledge search (`kind: rag`), webhook delivery, OIDC discovery and JWKS, the built-in model gateway's upstream, the GitHub forge, the S3 blob store, and the PostgreSQL control store trust the bundle the trusted layers name when `yunta daemon start` runs (machine, organization, and personal, or machine and organization under `--listen`). A changed bundle reaches them at the next daemon restart. When a trusted layer does not parse or the bundle does not load, the daemon still starts, so that `yunta check --config` can report the cause, and it trusts nothing in the bundle's place: the forge, webhook deliveries, and knowledge searches fail with the configuration's diagnostic until `yunta daemon restart` finds a bundle it can load, and a daemon that needs a client to start (OIDC, the S3 store, the PostgreSQL store, the built-in gateway) exits with code 1. `yunta migrate --postgres-url` trusts the same roots.

The system's roots in the combined file come from the first system roots file the machine has (such as `/etc/ssl/cert.pem` or `/etc/ssl/certs/ca-certificates.crt`); the daemon looks it up once, when it loads the bundle. On a machine with none, the combined file holds the bundle alone, and a launched tool that replaces its own roots with it trusts only the bundle. Every daemon screen says so: `yunta daemon status`, `yunta doctor`, the TUI's daemon screen, the desktop app's Migrations section, and the web app's Daemon page. The same screens say when the daemon has no trust store for its own clients, with the fix, beside each warning the daemon reports.

The bundle must be a regular PEM file of root certificates outside the repository, outside credential directories, and outside `permissions.read.deny`.

When a session fails and neither the CLI nor the egress proxy says why, Yunta checks the certificate of each model host the session reached with a TLS handshake of its own, through `network.upstream_proxy` when the host is public and one is set, against the roots the session was given. A host whose issuer those roots lack fails the session with `untrusted_certificate`, naming the host and the fix: add that issuer to `network.ca_bundle` and retry.

Client-side processes that run where no host configuration exists (CLI, MCP, and TUI against `--server`, the bridges, `yunta worker`, and `yunta login`) trust the system's roots plus the PEM file `YUNTA_CA_CERT` names.

Confinement blocks TLS CA trust-store variables (`SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `CARGO_HTTP_CAINFO`, `CODEX_CA_CERTIFICATE`, `SSL_CERT_DIR`) in `env.pass` so untrusted layers cannot hijack trust anchors; `yunta doctor` emits a non-blocking warning if `env.pass` still lists them or if ambient `HTTPS_PROXY`/`HTTP_PROXY` is set while `network.upstream_proxy` is unset.

### Routing through a local or corporate gateway

When your environment routes Claude Code, Codex, or ACP sessions through a local loopback proxy or an internal corporate gateway, set the provider's `gateway` in `~/.yunta/config.yaml` (personal scope) or an organization/machine layer—never in repository `.yunta/config.yaml`. The gateway's credential is one of the provider's `secrets`, and its root CA goes in `network.ca_bundle`:

```yaml
version: 1
network:
  ca_bundle: "/etc/ssl/certs/corp-ca.pem"
secrets:
  CORP_GATEWAY_TOKEN:
    env: CORP_GATEWAY_TOKEN
providers:
  claude:
    cli: claude
    gateway:
      url: "http://127.0.0.1:18787"
      access: private
    secrets:
      - ANTHROPIC_AUTH_TOKEN: CORP_GATEWAY_TOKEN
```

Because the secret lands in a Claude Code credential variable, the session never sees your own Claude login. With a gateway, Claude's public hosts stay closed unless the provider's `hosts:` lists them. The [configuration reference](../reference/language.md) lists every gateway key.

When a Claude profile binds to a gateway under `loads: person`, Yunta passes `--setting-sources user` so untrusted repository `.claude/` settings cannot override gateway routing while personal `~/.claude/settings.json`, enterprise `managed-settings.json`, and Yunta's skills and MCP tools stay active.

Test gateway reachability inside the real OS sandbox (without injecting secrets) before starting a run:

```sh
yunta doctor --box --provider claude -- /usr/bin/nc -vz -w 2 127.0.0.1 18787
```

**Check the generated test command.** In a repository without a recognized build manifest, setup can select `true`. That command always succeeds. Replace it and confirm your test fails on a known bad change before trusting the result.

## Check readiness

```sh
yunta check --config
yunta doctor
yunta provider probe codex
yunta provider status
yunta provider models
yunta check yunta/fix
```

| What you see | What to do |
| --- | --- |
| Project not initialized | Run setup in the repository that owns the workflow. |
| A provider cannot launch | The preflight and `yunta provider status` name each issue a session would be refused with, by its code, message, and fix (such as `provider_binary_not_found` or `provider_login_missing`); follow its fix. `yunta check --config` names the ones an edit to a configuration layer fixes (such as `provider_secret_undeclared` or `read_deny_hides_provider_path`), so a configuration that is right passes on a machine with no CLI installed and no login. `doctor` can exit 1 even when the command-only tutorial works. |
| Sandbox unavailable | Check the [platform requirements](../explanation/security-and-sessions.md) before launching an agent. |
| Gateway unavailable or denied | Confirm the local gateway is listening, verify `yunta doctor --box --provider <id> -- <cmd>`, and check `yunta check --config` for policy or configuration errors. |
| `read_deny_hides_provider_path` | A `permissions.read.deny` entry hides what a session of that provider opens: its binary, its toolchain (including `~/.codex/packages`), or the login it uses. Narrow the entry. An entry may use `*` only in its last component; a layer with any other pattern does not parse. For full isolated `CODEX_HOME` on macOS when using ChatGPT login, set `cli_auth_credentials_store = "file"` in `~/.codex/config.toml` or use API keys or a gateway. |
| Unknown runner or command | Match the workflow's role and `run` names to the project configuration. |
| The wrong base or files | Inspect the configured base and Git status. Use `--base` for another ref or `--with-changes` to include local edits deliberately. |

## Take a fix to a pull request

Use a project with a real test suite. For GitHub delivery, check the Git remote, push access and the daemon's GitHub credentials. Yunta can infer the repository from `origin` or use `forge.repo`, resolves the repository default base branch and allowed merge method (merge commit, squash, or rebase) from GitHub, refuses HTTP redirects (`http.followRedirects=false`, so a renamed repository requires updating the remote URL) so bearer tokens cannot leak, and keeps remote Git pushes and fetches hook-free while authenticating HTTPS remotes via an ephemeral `0600` `GIT_ASKPASS` helper (host-filtered to trusted forge hosts) or forwarding `SSH_AUTH_SOCK` and `GIT_SSH_COMMAND` for SSH remotes. Re-pushes to an existing pull request branch pin `--force-with-lease` to the commit SHA Yunta last pushed so external reviewer commits or forge branch syncs stop the push instead of being overwritten. Keep tokens out of project YAML. A daemon using `GITHUB_TOKEN` or `GH_TOKEN` needs the credential in its own environment.

```sh
yunta run yunta/fix 'Apply free shipping to orders of $50 or more' --ask always
```

Inspect the waiting decision before choosing an option. A failure asks for recovery. At the starter workflow's `ship` gate, `revise` routes the work back and `ship` authorizes a push and a pull request. Use the next commands only when you intend to publish the change.

```sh
yunta decide <run-id> --json
yunta decide <run-id> ship
yunta status <run-id> --json
```

Check the pull request URL and verify the receipt when the run finishes. Workflows that wait on an external forge gate can use `yunta sync <run-id>` to refresh that state. The starter's shipping choice is a local gate.

[Choose a different workflow](../gallery.md) · [Start from an issue](bridges.md) · [Recover a stopped run](recovery.md)
