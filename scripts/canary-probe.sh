#!/usr/bin/env bash
# Launch the newest release of one provider CLI through the built `yunta`, as a run launches it,
# and send it one turn: `yunta provider probe <provider> --turn`. The key comes from the
# environment variable the provider's repository secret fills, through a personal `secrets:`
# entry; with no key the provider is skipped and the step summary says so. The canary workflow
# runs it on a fresh CI runner after `cargo build --bin yunta --locked`. It installs the CLI into
# `$HOME`, so it runs nowhere else: on a workstation, `cargo xtask canary` drives a live session.
set -euo pipefail

provider="${1:-}"
case "$provider" in
  claude) secret=ANTHROPIC_API_KEY ;;
  codex) secret=OPENAI_API_KEY ;;
  *)
    echo "usage: $0 claude|codex" >&2
    exit 2
    ;;
esac
if [[ "${GITHUB_ACTIONS:-}" != true ]]; then
  echo "$0 installs $provider into \$HOME, so it runs only on a CI runner; on your machine run cargo xtask canary --provider $provider" >&2
  exit 2
fi

# From here the key is a shell variable no child inherits. Only the probe's environment holds it:
# every other process this script starts, the download, the installer and the daemon's stop among
# them, runs without it.
key="${!secret:-}"
unset "$secret"
cd "$(dirname "$0")/.."
yunta="$PWD/target/debug/yunta"
if [[ -z "$key" ]]; then
  echo "skipped $provider: the repository has no $secret secret" | tee -a "$GITHUB_STEP_SUMMARY"
  exit 0
fi

# Each CLI comes from its author's own installer at its latest release: the canary exists to
# learn that the newest CLI still launches.
case "$provider" in
  claude) curl -fsSL https://claude.ai/install.sh | bash ;;
  codex) curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh ;;
esac
export PATH="$HOME/.local/bin:$PATH"

# A Yunta home per provider: the daemon the probe starts inherits the probe's environment, which
# holds this provider's key alone, and the next provider's probe starts a daemon of its own.
export YUNTA_HOME="$HOME/.yunta-$provider"
mkdir -p "$YUNTA_HOME"
cat > "$YUNTA_HOME/config.yaml" <<EOF
version: 1
secrets:
  $secret:
    env: $secret
providers:
  $provider:
    cli: $provider
    secrets:
      - $secret
EOF

cd "$RUNNER_TEMP"
status=0
output="$(export "$secret=$key"; "$yunta" provider probe "$provider" --turn 2>&1)" || status=$?
"$yunta" daemon stop > /dev/null 2>&1 || true
printf '%s\n' "$output"
{
  echo "### $provider"
  echo
  echo '```text'
  printf '%s\n' "$output"
  echo '```'
} >> "$GITHUB_STEP_SUMMARY"
exit "$status"
