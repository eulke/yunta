#!/usr/bin/env bash
# Exercise the examples extracted by the static manual build, without a model or a forge.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
examples="$root/target/manual-examples"
bin="$root/target/debug/yunta"

if [[ ! -x "$bin" || ! -s "$examples/routes.txt" ]]; then
  echo "Run cargo build --bin yunta --locked and npm --prefix web run docs:build first." >&2
  exit 1
fi

# Compare the gallery's forward paths to the engine's simulation after the depth gate.
while read -r depth expected; do
  trace="$(cargo run --locked -q -p yunta-domain --example walk -- \
    packs/fragua/workflows/fragua.yaml --config crates/domain/tests/fixtures/pack-config.yaml \
    --gate kind=bug --gate "depth=$depth" --gate approve-plan=approve --gate ship=ship)"
  actual="$(awk '/^  depth / {seen=1; next} seen && /^  / {print $1}' <<< "$trace" | paste -sd ' ' -)"
  if [[ "$actual" != "$expected" ]]; then
    echo "$depth route differs from '$expected'" >&2
    echo "$trace" >&2
    exit 1
  fi
done < "$examples/routes.txt"

tmp="$(mktemp -d /tmp/yunta-manual.XXXXXX)"
export HOME="$tmp/home" YUNTA_SOCKET="$tmp/yunta.sock" YUNTA_DATA_DIR="$tmp/data"
unset YUNTA_SERVER YUNTA_TOKEN
mkdir -p "$HOME/.yunta" "$tmp/repo"
# Unless this says no, the daemon asks the network for the public price list.
echo 'prices: { source: off }' > "$HOME/.yunta/config.yaml"
cd "$tmp/repo"
cleanup() {
  "$bin" daemon stop >/dev/null 2>&1 || true
  rm -rf "$tmp"
}
trap cleanup EXIT
git init -q -b main
git config user.name "Manual Test"
git config user.email "manual@example.invalid"
printf '%s\n' '# Webhook service' > README.md
git add README.md
git commit -q -m "Initialize webhook service"
"$bin" init --dry-run
"$bin" init
"$bin" check yunta/fix
mkdir -p .yunta/workflows
cp "$examples/.yunta/workflows/intro.yaml" .yunta/workflows/
"$bin" check intro
status=0
"$bin" run intro --json > "$tmp/run.json" || status=$?
if [[ "$status" != 3 ]]; then
  cat "$tmp/run.json" >&2
  exit 1
fi
id="$(python3 -c 'import json,sys; run=json.load(sys.stdin); assert run["status"]=="waiting"; print(run["id"])' < "$tmp/run.json")"
"$bin" decide "$id" --json
"$bin" decide "$id" accept
"$bin" verify "$id" --json | python3 -c 'import json,sys; assert json.load(sys.stdin)["ok"] is True'

cp -R "$examples/.yunta" "$examples/src" "$examples/tests" .
"$bin" check --config
"$bin" check backoff
if sh tests/retry.sh; then
  echo "The example test accepts the uncapped retry delay." >&2
  exit 1
fi
cat > src/retry.sh <<'EOF'
attempt="$1"
delay=1000
i=0
while [ "$i" -lt "$attempt" ]; do
  delay=$((delay * 2))
  if [ "$delay" -ge 30000 ]; then
    delay=30000
    break
  fi
  i=$((i + 1))
done
echo "$delay"
EOF
sh tests/retry.sh
echo "Manual examples pass."
