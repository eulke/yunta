# Public Events, Webhooks, and External Bridges

Yunta bridges sit outside the daemon and communicate strictly over the public JSON-RPC 2.0 protocol with `Surface::Bridge` using a `bridge_relay` service token.

## Outward public event stream and webhooks

External consumers read outward run lifecycle events (`run_started`, `decision_opened`, `decision_resolved`, `pull_request_opened`, `pull_request_changed`, `run_stopped`, `run_finished`, `run_closed`, `merge_queue_merged`, `merge_queue_evicted`, `RunsPruned`) using named cursors:

```bash
yunta events --public --reader github-bridge
yunta events ack github-bridge 42
```

Signed outbound webhooks are managed with `yunta webhook set <name> <url> <secret>`, `webhook list`, and `webhook remove <name>`. Every delivery signs `"{timestamp_ms}.{body}"` with RFC 2104 HMAC-SHA256, retries up to 3 attempts, and reports exhausted deliveries in `GET /healthz` and `GET /metrics`.

## Shared `/yunta` bridge commands and delegated identity

All three runnable bridges parse `/yunta` commands through one shared command parser:

- `/yunta run [workflow] [prompt]` starts a new work item via `ingestion.submit`.
- `/yunta note [--decision <id>] <address> <text>` appends a structured `decision.note` event identical to `yunta decide --note` (recording `actor.via: bridge`).
- `/yunta decide [--decision <id>] <option> [text]` resolves the open decision via `decision.resolve` on GitHub and Jira; on Slack, 1-step `/yunta decide` resolution in threads is refused (`confirmation_modal_required`) and slash `/yunta decide` opens the 2-step Block Kit confirmation modal before committing.
- `/yunta say [--interrupt] [--session <node>] <message>` steers or interrupts the live session via `session.steer` / `session.interrupt`.
- `/yunta stop`, `/yunta resume [--runner <name>]`, `/yunta close`, and `/yunta grant <amount> [--cap <cap>]` control the correlated run.

When multiple decisions are open or multiple sessions are live, the bridge refuses ambiguous commands and lists the valid `--decision` or `--session` targets.

Every human-triggered mutation sent with a `bridge_relay` service token must carry `delegated_actor`. The server refuses self-acting `bridge_relay` mutations, verifies `policy.trusted_identity_mapping`, rejects replayed `webhook_event_id` values via `delegated_approvals`, resolves the human identity through `identity_mappings`, and records the bridge service account in `actor.relayed_by`. Without `trusted_identity_mapping`, bridge comments include single-use `gate_link` URLs (`token.create` with `purpose: gate_link`, 15-minute lifetime, `viewer` role) when `--public-url` is configured, preserving optional `place` and `lines` deep-link query parameters across the `303 See Other` handoff while stripping the token.

## Running the GitHub bridge

`yunta bridge github` runs an HTTP webhook listener (`POST /webhook`, `GET /healthz`) verifying `X-Hub-Signature-256` fail-closed with constant-time HMAC-SHA256, deduplicating `X-GitHub-Delivery` replays, classifying `ContentTrust` from `author_association` and fork state, ignoring bot accounts and the bridge anti-loop marker, translating pull request reviews into `run.sync`, and polling `events.since`/`events.ack` to post compact host-native decision comments (pull request state, required checks summary, `/yunta note` hints, optional anchored `gate_link` links) and receipts through `yunta-forge`:

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge github \
  --listen 127.0.0.1:8781 \
  --webhook-secret "$YUNTA_GITHUB_WEBHOOK_SECRET" \
  --repo owner/repo \
  --github-token "$GITHUB_TOKEN"
```

## Running the Jira bridge

`yunta bridge jira` runs an HTTP webhook listener (`POST /webhook`, `GET /healthz`) verifying either HMAC-SHA256 (`X-Hub-Signature`) or Atlassian Connect HS256 JWTs (`alg`, `exp`, `nbf`, `iss`, `aud`, canonical `qsh`, and `sub` actor identity binding) fail-closed, accepts native Jira Cloud issue/comment webhooks, ignores bot accounts and comments carrying the hidden `yunta.bridge` property, converts stacked Markdown summaries into Atlassian Document Format (ADF) without exposing raw HTML comments, and polls `events.since`/`events.ack` to post ADF comments, anchored `gate_link` handoffs, pull request remote links, and configured workflow transitions:

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge jira \
  --listen 127.0.0.1:8782 \
  --webhook-secret "$YUNTA_JIRA_WEBHOOK_SECRET" \
  --jira-url https://acme.atlassian.net \
  --jira-email bot@acme.example \
  --jira-api-token "$YUNTA_JIRA_API_TOKEN" \
  --allowed-org-group engineering
```

## Running the Slack bridge

`yunta bridge slack` runs an HTTP receiver (`POST /slack/events`, `POST /slack/commands`, `POST /slack/interactions`, `GET /healthz`) verifying `X-Slack-Signature` and enforcing a 5-minute `X-Slack-Request-Timestamp` replay window fail-closed, responds to `url_verification` challenges, ignores bot messages, enforces `--allowed-user` allowlists, relays plain thread replies as `session.steer`, opens 2-step Block Kit confirmation modals via `views.open` (24-character title and label ceiling, 400 ms duplicate-click and confirm lock, shared `openedPlaces` progress, and live `reviewRev` staleness checks before committing on `view_submission`), and polls `events.since`/`events.ack` to post Block Kit decision cards (with plain-text fallback, option buttons, and optional anchored `gate_link` button) and receipts via `chat.postMessage`:

```bash
yunta --server https://yunta.example --token "$YUNTA_TOKEN" bridge slack \
  --listen 127.0.0.1:8783 \
  --signing-secret "$YUNTA_SLACK_SIGNING_SECRET" \
  --bot-token "$YUNTA_SLACK_BOT_TOKEN" \
  --channel C0123456789
```
