# Configure a repository for real changes

Start with a Git repository that has an initial base commit. Decide which agent profile handles each workflow role, which test command proves a change works, and how pull requests publish.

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

Initialization creates `.yunta/config.yaml` and installs `starter` and [`workflow-builder`](writing-workflows.md#build-a-workflow-from-an-example). The generated `starter_agent_profiles` fill gaps in your profiles. A shared profile with the same name takes precedence. **New run** offers initialization to an administrator in an unconfigured repository and shows the file before writing it. To try a local decision without a provider, follow the [5-minute quickstart](../tutorial.md).

## Connect a provider and a real test

Install and authenticate a [supported provider CLI](../compatibility.md#provider-cli-version-matrix) on the execution host. Open **Settings** and select **Personal**, **Server** or your organization. Configure **Agents** once for these projects.

1. In **Agent profiles**, configure `builder` and add `auditor`. For each profile, choose a provider and a model. You can follow the CLI’s default, follow a family such as Opus or select a fixed version.
2. In **Workflow roles**, choose **Assign role**. Enter `reviewer`, select `auditor` and choose **Add assignment**. Review your changes and save.
3. Open **Settings → Projects**, select the checkout and open **Commands**. Set `test` to the command that tests your repository.
4. Check the effective values, review the changes and save. If someone else saves first, compare your draft with the current file before you replace their changes.

In the project, **YAML** opens the same draft as the fields. Use it to repair a file that fails validation. To keep both the profiles and the test command in the repository, use a project configuration like this one.

```yaml config=project
version: 1
agent_profiles:
  builder: { provider: codex }
  auditor: { provider: codex }
assignments:
  reviewer: auditor
commands:
  test: { cmd: "sh tests/retry.sh" }
```

A **role** describes a job in a workflow. An **agent profile** says which provider and model do that job. Here, `yunta/fix` uses the profile named `builder` for its `builder` role. The `reviewer` role in `yunta/review` uses `auditor`. The assignment also covers other workflows that ask for `reviewer`, even when they supply a [default model](../reference/language.md#workflow-roles-and-agent-profiles).

Set a profile or assignment under the project's **Agents** section when it should differ from the shared choice. Editing a shared profile here copies its entire definition into the repository. Review its [icon and personality](../reference/language.md#agent-profile-identity) before committing. **Reset** removes a project assignment and uses the shared choice again.

Under **General**, a checked **Use default** box keeps the switch at the effective value. Clear it to set a project value, even if it matches today's default. Check it again to remove the exception. Under **Session settings**, a project can isolate the CLI. Only trusted settings can enable personal CLI configuration.

Check the effective value before you save. If your personal settings limit parallel runs to two, requesting eight in the project still allows two. Reset the field to follow the parent. The adoption ceiling also respects organization policy. Raising it leaves each pack at its current adoption level.

Enter the whole command, including any line breaks. To remove a command, delete its entry. An empty program fails validation. A valid file can still refer to a provider or environment that this machine lacks. Check readiness for the workflow before you run it.

### Choose a provider for one run

Open **New run**, pick a workflow and choose the model button under the text. Pick one model for all steps, or one for each step. Steps that require several reviewers keep all their seats. If a provider is unavailable, the screen says so and offers a model that can launch. To add another one, save an agent profile in **Settings → Agents** and return to your draft.

Your choices apply to this run only. **Workflow default** undoes them.

A setup check can find an installed CLI even when it cannot complete a turn. It cannot confirm provider access or remaining credits. A quota warning means a turn in this project exhausted that provider's quota within the past hour. It clears after a successful turn on that provider, after an hour, or when the daemon restarts. To see how much of your plan is used before it runs out, open **Providers** or run `yunta provider plans`. A test turn can cost money. Send one only if you want to test access to the provider. The provider can choose a different model for that test.

### Let tests start servers

On macOS a step reaches no port of your machine unless something says so. When a test starts a server, or a tool talks to itself over a port, add `localhost` to the command that runs it:

```yaml
version: 1
commands:
  test: { cmd: "npm test", network: [localhost] }
```

To open it for every step and check of the project, put it in the configuration instead:

```yaml
version: 1
network:
  hosts: [localhost]
```

The servers that you have running stay out of reach, and on macOS their ports too: a test that always uses port 3000 stops while your own server has it. On Linux each step has ports of its own. [What each value of `network` opens](../reference/language.md#what-a-step-reaches-network)

### Set up the side chat

Questions about a run need no setup when the run uses Claude Code, or Codex 0.179 or later. The provider that the run already uses answers with a light model. To choose who answers, or to limit what a day can cost, edit your personal configuration (`~/.yunta/config.yaml`). On a server that others use, edit the machine or organization layer, because it reads nobody's personal file:

```yaml
version: 1
agent_profiles:
  answers:
    provider: codex
side_chat:
  agent_profile: answers
  cost_per_day: $1
```

- **Name an agent profile** when the run uses Antigravity or another ACP CLI. Those CLIs keep their conversations, so they cannot answer.
- **Give Codex an API key** on Linux, or when it keeps its login in the Keychain. A question cannot use those logins. Declare the key as a [secret of the provider](../reference/language.md#provider-gateways-and-secrets-providersidgateway-providersidsecrets).
- **Turn it off** with `side_chat.enabled: false`. A project file can turn it off and lower the limit of the day. It cannot choose the agent profile or raise the limit.
- **Limit the day** with `cost_per_day`, `tokens_per_day`, or both. Each person has their own 24 hours. Without either, there is no limit.
- **Nobody can ask** with `sandbox: external`, or while the project is at the [limit of its organization](organizations.md#limit-what-projects-spend).

A change applies to the next question. [What each key means](../reference/cli-and-config.md#side-chat-keys) · [What a question can read](../explanation/security-and-sessions.md#questions-about-a-run)

### Corporate TLS root CAs and upstream proxies

When a corporate TLS-inspecting proxy or internal certificate authority signs outbound HTTPS connections, set `network.ca_bundle` and `network.upstream_proxy` in the machine (`/etc/yunta/config.yaml`), organization, or personal (`~/.yunta/config.yaml`) layer—never in repository `.yunta/config.yaml`:

```yaml
version: 1
network:
  upstream_proxy: "http://proxy.corp.internal:8080"
  ca_bundle: "/etc/ssl/certs/corp-root-ca.pem"
```

`network.ca_bundle` is the one trust store of everything Yunta runs, and one bundle holds every root you trust, including the root of a corporate gateway. Every process Yunta launches and every TLS client of the daemon trust the system's roots plus the bundle's:

- **Every process Yunta launches:** Yunta stages the bundle's certificates (`corp-ca.pem`) and a combined OS-root plus corporate bundle (`ca-bundle.pem`) read-only (`0444`) inside each session directory, writing each certificate again so that a private key, a comment, or any other text the file holds never reaches a launched process, and exports `NODE_EXTRA_CA_CERTS`, `SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `CARGO_HTTP_CAINFO`, and `CODEX_CA_CERTIFICATE` across agent sessions, model discovery, `yunta provider probe`, `yunta doctor --box`, networked command judges, closing checks, and environment seed commands. Each launch reads the bundle its live trusted layers name, so a rotated bundle reaches the next launch.
- **Every TLS client of the daemon:** Knowledge search (`kind: rag`), webhook delivery, OIDC discovery and JWKS, the built-in model gateway's upstream, the price list, the S3 blob store, and the PostgreSQL control store trust the bundle the trusted layers name when `yunta daemon start` runs (machine, organization, and personal, or machine and organization under `--listen`). A changed bundle reaches them at the next daemon restart. `yunta migrate --postgres-url` trusts the same roots.
- **A bundle that does not load:** When a trusted layer does not parse or the bundle does not load, the daemon still starts, so that `yunta check --config` can report the cause, and it trusts nothing in the bundle's place. Webhook deliveries and knowledge searches fail with the configuration's diagnostic until `yunta daemon restart` finds a bundle it can load, and a daemon that needs a client to start (OIDC, the S3 store, the PostgreSQL store, the built-in gateway) exits with code `1`.
- **System roots:** The system's roots in the combined file come from the first system roots file the machine has (such as `/etc/ssl/cert.pem` or `/etc/ssl/certs/ca-certificates.crt`); the daemon looks it up once, when it loads the bundle. On a machine with none, the combined file holds the bundle alone, and a launched tool that replaces its own roots with it trusts only the bundle. Every daemon screen says so: `yunta daemon status`, `yunta doctor`, the TUI's daemon screen, the desktop app's Migrations section, and the web app's Daemon page. The same screens say when the daemon has no trust store for its own clients, with the fix, beside each warning the daemon reports.
- **The bundle file:** It must be a regular PEM file of root certificates outside the repository, outside credential directories, and outside `permissions.read.deny`.
- **An issuer the roots lack:** When a session fails and neither the CLI nor the egress proxy says why, Yunta checks the certificate of each model host the session reached with a TLS handshake of its own (through `network.upstream_proxy` when the host is public and one is set) against the roots the session was given. A host whose issuer those roots lack fails the session with `untrusted_certificate`, naming the host and the fix: add that issuer to `network.ca_bundle` and retry.
- **Client-side processes:** Processes that run where no host configuration exists (the CLI, MCP, and TUI against `--server`, the bridges, `yunta worker`, and `yunta login`) trust the system's roots plus the PEM file `YUNTA_CA_CERT` names.
- **The upstream proxy:** `network.upstream_proxy` must be an `http://` URL with a host. Any other value refuses a provider's launch with `upstream_proxy_invalid` before anything starts, so the launch's public traffic never leaves without the proxy. The issue never shows the value, which may hold the proxy's credential.
- **Trust-store variables:** Confinement blocks TLS CA trust-store variables (`SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO`, `CARGO_HTTP_CAINFO`, `CODEX_CA_CERTIFICATE`, `SSL_CERT_DIR`) in `env.pass` so untrusted layers cannot hijack trust anchors. `yunta doctor` warns, without blocking, if `env.pass` still lists them or if ambient `HTTPS_PROXY`/`HTTP_PROXY` is set while `network.upstream_proxy` is unset.

### Routing through a local or corporate gateway

When your environment routes Claude Code, Codex, or ACP sessions through a local loopback proxy or corporate gateway, set the provider's `gateway` in `~/.yunta/config.yaml` (personal scope) or an organization/machine layer—never in repository `.yunta/config.yaml`. The gateway's credential is one of the provider's `secrets`, and its root CA goes in `network.ca_bundle`:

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

Because the secret lands in a Claude Code credential variable, the session never sees your own Claude login. With a gateway, Claude's public hosts stay closed unless the provider's `hosts:` lists them. The [configuration reference](../reference/language.md#provider-gateways-and-secrets-providersidgateway-providersidsecrets) lists every gateway key.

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
yunta provider probe codex
yunta provider status
yunta provider models
yunta check yunta/fix
```

| Symptom | First action |
| --- | --- |
| Project not initialized | Run `yunta init` at the repository root that owns the workflow. |
| A provider cannot launch | Follow the fix of each issue the preflight and `yunta provider status` name by code, message, and fix (such as `provider_binary_not_found` or `provider_login_missing`): the issues a session would be refused with. `yunta check --config` names the ones an edit to a configuration layer fixes (such as `provider_secret_undeclared` or `read_deny_hides_provider_path`), so a configuration that is right passes on a machine with no CLI installed and no login. The [recovery table](recovery.md#quick-symptom-table) gives the fix for each login and link issue. (`yunta doctor` can exit `1` even when command-only runs work.) |
| Sandbox unavailable | Review [OS confinement prerequisites](../explanation/security-and-sessions.md). |
| Gateway unavailable or denied | Confirm the gateway is listening, test `yunta doctor --box --provider <id> -- <cmd>`, and check `yunta check --config` for policy errors. |
| Unknown agent profile or command | Check the [role assignment or workflow default](../reference/language.md#workflow-roles-and-agent-profiles). Without either, define an agent profile with the same name as the role. Match `run:` to a key under `commands:`. |
| Wrong base commit or dirty tree | Check `project.base` and `git status`; pass `--base <ref>` or `--with-changes` explicitly when intended. |

## Take a fix to a pull request

[Select the provider in Settings → Delivery](../reference/cli-and-config.md#select-a-pull-request-connector). Open **Projects**, select the checkout and confirm the detected repository and account under **Pull requests**. The connector reads the base branch and handles pull requests. The daemon keeps Git fetch and push separate from the connector's grant.

For a private repository, configure an SSH remote and make the SSH agent available to the daemon through `SSH_AUTH_SOCK` or set its `GIT_SSH_COMMAND`. The daemon does not use a connector grant or an environment token to authenticate an HTTPS push. Git runs without hooks or HTTP redirects. When updating a branch, Yunta uses `--force-with-lease` with the last commit it pushed to protect other people's commits.

Run the starter fix workflow with explicit human approval.

```sh
yunta run yunta/fix 'Cap webhook retry backoff at 30 seconds' --ask always
```

Inspect the waiting decision before resolving. At the `ship` gate, `revise` routes back to `fix`, `local` keeps the verified commit on a local branch, and `ship` pushes and opens the pull request:

```sh
yunta decide <run-id> --json
yunta decide <run-id> ship
yunta status <run-id> --json
```

Verify the receipt (`yunta verify <run-id> --json`) once finished. A gate that the forge answers takes no note in Yunta. Comment on the pull request instead. The gate answers itself once the pull request reaches a state that its options name, such as approved, merged, or closed. `yunta sync <run-id>` asks the forge at once.

[Choose a workflow from the gallery](../gallery.md) · [Start runs from GitHub, Jira, or Slack](bridges.md) · [CLI and config reference](../reference/cli-and-config.md)
