#!/usr/bin/env bash
set -euo pipefail

# Runs Playwright Chromium E2E against a real compiled `yunta daemon` serving
# the production Vite bundle from `target/web-dist/` across desktop (1440x900),
# tablet (728x900), and mobile (390x844) viewports, cleaning up all temp files
# and daemon processes on exit.

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
YUNTA_BIN="${YUNTA_BIN:-$ROOT/target/debug/yunta}"
WEB_DIST="${YUNTA_WEB_DIST:-$ROOT/target/web-dist}"
REAL_HOME="$HOME"

if [ ! -x "$YUNTA_BIN" ]; then
  echo "error: yunta binary not found at $YUNTA_BIN" >&2
  exit 1
fi
if [ ! -f "$WEB_DIST/index.html" ]; then
  echo "error: built web bundle not found at $WEB_DIST/index.html (run cargo xtask web)" >&2
  exit 1
fi

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/yunta-web-e2e.XXXXXX")"
DAEMON_PID=""

cleanup() {
  if [ -n "$DAEMON_PID" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    kill -TERM "$DAEMON_PID" 2>/dev/null || true
    for _ in $(seq 1 30); do
      if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
        break
      fi
      sleep 0.1
    done
    kill -KILL "$DAEMON_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

HOME_DIR="$TMP_ROOT/home"
REPO_DIR="$TMP_ROOT/repo"
DATA_DIR="$TMP_ROOT/data"
SOCK_PATH="$TMP_ROOT/yunta.sock"
mkdir -p "$HOME_DIR" "$REPO_DIR/.yunta/workflows" "$DATA_DIR"

# Keep both the unavailable default and the optional test session independent
# of any provider logins on the machine running the browser.
export YUNTA_E2E_TEST_PROVIDER=0
mkdir -p "$TMP_ROOT/bin"
if [ "${1:-}" = "--with-test-provider" ]; then
  shift
  DOUBLE="$ROOT/target/debug/fake-codex"
  if [ ! -x "$DOUBLE" ]; then
    echo "Build the provider double with cargo build --locked --bin fake-codex first." >&2
    exit 1
  fi
  export YUNTA_E2E_TEST_PROVIDER=1
  mkdir -p "$HOME_DIR/.codex"
  cat > "$HOME_DIR/.codex/auth.json" <<'EOF'
{"auth_mode":"chatgpt","tokens":{"id_token":"test.fixture.fake","access_token":"fixture-only","refresh_token":"fixture-only","account_id":"fixture"}}
EOF
  # The double writes its own script, in the one directory it may write in, because the box of a
  # session need not let it read its neighbours. The box also refuses the temporary file a shell
  # keeps a here-document in. A question about a run is asked in a directory named `desk`.
  cat > "$TMP_ROOT/bin/codex" <<EOF
#!/bin/sh
case "\$PWD" in
  */desk) session=fixture-codex-question
    turn='
      {"action":"voice","text":"It waits for you at \`review\`. {marker} <draft>Name the limit.</draft>"},
      {"action":"usage","input":900,"output":30,"cached":0}' ;;
  *) session=fixture-codex
    turn='
      {"action":"call_bridge_tool","tool":"submit","arg":"{\\"output\\":\\"summary\\",\\"value\\":\\"Summary from the configured runner\\"}"}' ;;
esac
printf '{
  "session_id": "%s",
  "resolved_model": "gpt-5.3-codex",
  "available_models": ["gpt-5.3-codex"],
  "turns": [[%s
  ]]
}
' "\$session" "\$turn" > "\$TMPDIR/script.json"
exec "$DOUBLE" --script "\$TMPDIR/script.json" "\$@"
EOF
  chmod +x "$TMP_ROOT/bin/codex"
fi

# Seed a tiny clean git repository with a changed file and commented workflow.
git -C "$REPO_DIR" init -q -b main
git -C "$REPO_DIR" config user.email "e2e@yunta.local"
git -C "$REPO_DIR" config user.name "Yunta E2E"
cat > "$REPO_DIR/app.rs" <<'EOF'
pub fn retry_delay_ms(attempt: u32) -> u64 {
    2u64.saturating_pow(attempt).min(30) * 1000
}
EOF
# Three visits allow the full review path. A person who retries the cap
# workflow's failing node three times reaches the cap.
cat > "$REPO_DIR/.yunta/config.yaml" <<'EOF'
project:
  base: main
limits:
  visits: 3
runners:
  builder: { provider: claude, model: sonnet }
  alternate: { provider: codex }
EOF
cat > "$REPO_DIR/.yunta/workflows/e2e-provider.yaml" <<'EOF'
version: 1
description: Preview a provider choice
defaults:
  runner: builder
  on_failure: { "*": ask }
nodes:
  write:
    kind: agent
    prompt: Summarize the repository
    outputs:
      summary: text
EOF
cat > "$REPO_DIR/.yunta/workflows/e2e-cap.yaml" <<'EOF'
version: 1
description: Live E2E cap decision workflow
defaults:
  on_failure: { "*": ask }
nodes:
  sort:
    kind: command
    script: "false"
EOF
cat > "$REPO_DIR/.yunta/workflows/e2e-flow.yaml" <<'EOF'
# e2e-preserve-comment
version: 1
description: Live E2E review workflow
defaults:
  on_failure: { "*": ask }
nodes:
  prepare:
    kind: command
    permissions: edit
    scope: [app.rs]
    script: |
      cat > app.rs <<'CODE'
      pub fn retry_delay_ms(attempt: u32) -> u64 {
          let base = 2u64.saturating_pow(attempt);
          base.min(30) * 1000
      }
      CODE
  review:
    kind: gate
    after: [prepare]
    ask: always
    message: Approve the retry delay change?
    shows: [changes]
    options:
      - { id: approve, label: Approve }
      - { id: adjust, label: Request adjustment, to: revise, max: 2 }
  ship:
    kind: gate
    ask: always
    after: [review]
    message: Confirm release handoff.
    options:
      - { id: done, label: Done }
  revise:
    kind: gate
    standby: true
    ask: always
    message: Confirm revision notes.
    options:
      - { id: ready, label: Ready }
EOF
# Leave one of the three visits available for the gate the Studio test inserts.
cat > "$REPO_DIR/.yunta/workflows/e2e-studio.yaml" <<'EOF'
# e2e-preserve-comment
version: 1
defaults:
  on_failure: { "*": ask }
nodes:
  prepare:
    kind: command
    script: echo ready
  ship:
    kind: gate
    after: [prepare]
    ask: always
    message: Confirm release handoff.
    options: [{ id: done, label: Done }]
EOF
git -C "$REPO_DIR" add .yunta app.rs
git -C "$REPO_DIR" commit -q -m "initial commit"

# Pick an ephemeral free loopback port cleanly via Python.
PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
BASE_URL="http://127.0.0.1:$PORT"

# Start real yunta daemon bound to loopback HTTP + Unix socket serving target/web-dist.
(
  cd "$REPO_DIR"
  exec env \
    PATH="$TMP_ROOT/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    HOME="$HOME_DIR" \
    YUNTA_SOCKET="$SOCK_PATH" \
    YUNTA_WEB_DIST="$WEB_DIST" \
    "$YUNTA_BIN" daemon start \
      --socket "$SOCK_PATH" \
      --listen "127.0.0.1:$PORT" \
      >"$TMP_ROOT/daemon.log" 2>&1
) &
DAEMON_PID="$!"

for _ in $(seq 1 100); do
  if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
    echo "error: yunta daemon exited early:" >&2
    cat "$TMP_ROOT/daemon.log" >&2 || true
    exit 1
  fi
  if [ -S "$SOCK_PATH" ] && curl -fsS "$BASE_URL/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done

if ! curl -fsS "$BASE_URL/healthz" >/dev/null 2>&1; then
  echo "error: yunta daemon failed to start:" >&2
  cat "$TMP_ROOT/daemon.log" >&2 || true
  exit 1
fi

# Mint an admin bearer token over the Unix socket for test fixture setup.
ADMIN_JSON="$(
  cd "$REPO_DIR"
  HOME="$HOME_DIR" YUNTA_SOCKET="$SOCK_PATH" \
    "$YUNTA_BIN" --json token create e2e-admin --role admin
)"
BEARER_TOKEN="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["token"])' "$ADMIN_JSON")"

# Start one seeded run so `prepare` edits `app.rs` in its worktree and `review` opens with a real diff.
SEED_RUN_JSON="$(
  curl -fsS -X POST "$BASE_URL/rpc" \
    -H "Content-Type: application/json" \
    -H "Authorization: Bearer $BEARER_TOKEN" \
    -d '{"jsonrpc":"2.0","id":1,"method":"run.start","params":{"workflow":"e2e-flow","request":"Idempotent retry delay","ask_always":true}}'
)"
SEEDED_RUN_ID="$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); assert "result" in d, d; print(d["result"]["id"])' "$SEED_RUN_JSON")"
SEEDED_DECISION_ID="$(python3 -c 'import json,sys; r=json.loads(sys.argv[1])["result"]; print(next(d["id"] for d in r["decisions"] if d["open"]))' "$SEED_RUN_JSON")"

DEC_JSON="$(
  curl -fsS -X POST "$BASE_URL/rpc" \
    -H "Content-Type: application/json" \
    -H "Authorization: Bearer $BEARER_TOKEN" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"decision.get\",\"params\":{\"run_id\":\"$SEEDED_RUN_ID\",\"decision_id\":\"$SEEDED_DECISION_ID\"}}"
)"
SEEDED_PLACE="$(python3 -c 'import json,sys; d=json.loads(sys.argv[1])["result"]; fs=list((d.get("diff_files") or {}).keys()); print("file:"+fs[0] if fs else "overview")' "$DEC_JSON")"
SEEDED_LINES="$(python3 -c 'import json,sys; d=json.loads(sys.argv[1])["result"]; df=d.get("diff_files") or {}; fs=list(df.keys()); print(df[fs[0]][0][0] if fs and df[fs[0]] else "")' "$DEC_JSON")"

# Preserve user Playwright browser cache path even when daemon used isolated HOME.
export YUNTA_E2E_URL="$BASE_URL"
export YUNTA_E2E_BEARER_TOKEN="$BEARER_TOKEN"
export YUNTA_E2E_RUN_ID="$SEEDED_RUN_ID"
export YUNTA_E2E_DECISION_ID="$SEEDED_DECISION_ID"
export YUNTA_E2E_PLACE="$SEEDED_PLACE"
export YUNTA_E2E_LINES="$SEEDED_LINES"
export YUNTA_E2E_WORKFLOW="e2e-flow"
export YUNTA_E2E_STUDIO_WORKFLOW="e2e-studio"
export YUNTA_E2E_CAP_WORKFLOW="e2e-cap"
export YUNTA_E2E_BIN="$YUNTA_BIN"
export YUNTA_E2E_SOCK="$SOCK_PATH"
export YUNTA_E2E_HOME="$HOME_DIR"
export YUNTA_E2E_REPO="$REPO_DIR"
if [ -z "${PLAYWRIGHT_BROWSERS_PATH:-}" ] && [ -d "$REAL_HOME/Library/Caches/ms-playwright" ]; then
  export PLAYWRIGHT_BROWSERS_PATH="$REAL_HOME/Library/Caches/ms-playwright"
fi

cd "$ROOT/web"
npm run test:e2e -- --project=chromium-desktop --project=chromium-tablet --project=chromium-mobile "$@"
