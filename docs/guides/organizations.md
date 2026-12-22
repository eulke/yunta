# Set policy across projects

A team wants every repository to use approved providers and protect the same checks. Put those limits in an organization policy. Project owners can narrow them. Without a policy bundle, a developer can start with [project configuration](configure.md).

**Rollout order** · Define the limits → Sign the bundle → Verify the active policy → Check a representative workflow → Inspect the audit trail

## Grant project access

Create a [workspace](workspace-and-knowledge.md) to grant a person or an identity provider group access to a project. A person's strongest matching grant applies within that workspace. The token role and project scope still restrict each action. An unscoped administrator manages the catalog.

A reader can inspect a project. A runner can also start work. An approver can also answer decisions and accept [requests from other teams](cluster-and-initiatives.md#request-work-from-another-team). Organization policy still governs providers, budget and approvals.

Project history follows the registered project across workspaces. Share a project only with people who may see its runs. To share an operation without that visibility, publish it from the owning workspace. Workspace knowledge selection limits the sources a session can use. Each source still applies its own project and group rules.

## Policy ceilings and monotonic clamping

An organization policy sits above project and person configuration layers and expresses ceilings only:

- `providers_allow` and `models_allow` restrict which providers and models any project can invoke.
- `allow_personal_private_gateways` (default `true`) controls whether developers can bind `access: private` gateways in personal configuration; setting it to `false` permits private gateways only from organization or machine configuration layers.
- `network_ceiling` (`none` < `allowlist` < `open`) and wildcard-capable `network_hosts_deny` (`*.example.com`, glob patterns, and canonical loopback aliases `localhost` / `127.0.0.1` / `[::1]`) limit egress reach at preflight, run start, run resume, `config.check`, and proxy bind time. Under `network_ceiling: none`, only built-in provider API hosts or organization/machine-defined gateway endpoints (filtered by `network_hosts_deny`) are permitted; personal gateways and project-declared `providers.*.hosts`, `mcp.*.hosts`, and `commands.*.network` are rejected.
- `permissions_paths_deny`, `guards_required`, `ask_floor`, `sandbox_external_forbid`, and `packs_publishers_allow` enforce repository write denials, mandatory guard commands, unbypassable approval gates, native confinement requirements (including on `box.run` and `run.resume`), and permitted pack publishers.
- `execution` (`local` or `remote_only`) forces sensitive repositories to execute exclusively on the team server (including `box.run` and `run.resume`).
- `no_self_approval` persists run starters in SQLite so the actor who started a run cannot resolve its approval gates even across daemon restarts.
- `max_tokens_per_run`, `daily_spend_ceiling_cents`, `monthly_spend_ceiling_cents` (tracked per registered project—including auto-registered local git repositories—in the control store with automatic UTC midnight and month-boundary rollover; pair with `execution: remote_only` when strict centralized enforcement on the team server is required), and `rate_limit_per_minute` cap run cost and request bursts.
- `redaction_patterns` adds regular expressions to the secret filter across daemon logs, `daemon.diagnose`, and command outputs.
- `metrics_allowed`, `actor_attribution_ceiling` (`none`, `team`, `individual`), and `learning_allowed` toggle aggregate metrics (`GET /metrics`, `run.stats`, `metrics.*`), per-actor/per-team attribution ceilings across learning signal writes and reads, and learning independently.

Lower configuration layers can tighten ceilings further but can never widen them.

## Signed policy bundles (zero per-step network calls)

Inspect or update organization policy through CLI or MCP:

```bash
yunta policy status
yunta policy save org-policy.json
```

The team server signs each policy bundle with Ed25519 and a short expiration window (`expires_at_ms`), persists the signed bundle in SQLite `policy_state`, and verifies its Ed25519 signature on reload. Every runtime check evaluates directly against the verified in-memory bundle without per-step network calls. Tampered or expired bundles are refused before starting new runs.

## Key-through-gateway and JWKS

When the optional included model gateway is enabled (`--gateway-upstream <url>` + `--gateway-api-key-env <env>`, or `YUNTA_GATEWAY_UPSTREAM` / `YUNTA_GATEWAY_API_KEY`) on a remote listener (`--listen`), every newly opened provider session whose protocol matches the configured `YUNTA_GATEWAY_PATH` automatically receives a short-lived RFC 7515 EdDSA JWT run token (`YUNTA_RUN_TOKEN`, routed via `YUNTA_GATEWAY_URL`, `YUNTA_GATEWAY_HEADER`, and provider base URL/token environment variables, pinned to the exact gateway `(host, port)` endpoint in the session egress proxy, and added to the session redactor) rather than raw provider API keys:

- `GET /.well-known/jwks.json` publishes the server's RFC 8037 Ed25519 (`OKP`) public key so external corporate gateways can verify the exact same JWT run tokens.
- `POST /gateway/v1/messages` (plus `/gateway/messages`, `/gateway/v1/responses`, and `/gateway/v1/chat/completions`) verifies the EdDSA JWT signature, expiration, allowed model list, and `max_tokens` cap (including cumulative per-run usage), injects the server-side provider API key, and streams HTTP/HTTPS and `text/event-stream` SSE responses directly from the upstream provider endpoint without buffering.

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

[Configure authentication](server.md) · [Classify incoming work](ingestion-and-adoption.md) · [Understand the security model](../../SECURITY.md)
