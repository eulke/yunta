# Public Events, Webhooks, and External Bridges

Yunta bridges sit outside the daemon and communicate strictly over the public JSON-RPC 2.0 protocol with `Surface::Bridge`.

## Outward public event stream and webhooks

External consumers read outward run lifecycle events (`run_started`, `decision_opened`, `decision_resolved`, `pull_request_opened`, `pull_request_changed`, `run_stopped`, `run_finished`, `run_closed`) using named cursors:

```bash
yunta events --public --reader github-bridge
yunta events ack github-bridge 42
```

Signed outbound webhooks are managed with `yunta webhook set <name> <url> <secret>`, `webhook list`, and `webhook remove <name>`. Every delivery signs `"{timestamp_ms}.{body}"` with RFC 2104 HMAC-SHA256, retries up to 3 attempts, and reports exhausted deliveries in `GET /healthz` and `GET /metrics`.

## GitHub pull request bridge

`yunta-bridge-github` polls `events.since` with a named cursor, formats decision and receipt comments via `yunta-render` and `surco-markdown::description` within GitHub's character budget, and handles inbound pull request events:

- Pull request reviews trigger `run.sync`.
- `/yunta note <address> <text>` appends a structured `decision.note` event identical to `yunta decide --note` (recording `actor.via: bridge`).
- `/yunta decide <option> [text]` resolves the open decision via `decision.resolve`.
- `/yunta say <message>` steers the live session via `session.steer`.

## Slack decision card bridge

`yunta-bridge-slack` formats decisions via `yunta-render` and `surco-markdown::chat` under Slack's `Limits::SLACK` budget with interactive option buttons, checks every inbound Slack user id against its allowlist (rejecting unauthorized users with `forbidden`), and forwards button clicks and `/yunta note|decide|say` slash commands to the daemon over `Surface::Bridge`.
