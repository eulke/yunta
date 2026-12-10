#!/bin/sh
# Yunta installer.
#
# Prefers a precompiled binary from a GitHub release, verified by SHA-256
# against that release's checksums.txt before anything is extracted. If no
# release exists yet for the resolved version/platform, falls back to
# building from source. Either way: no sudo, installs to ~/.local/bin (or
# $YUNTA_INSTALL_DIR), warns about PATH, and closes by suggesting
# `yunta doctor`.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/eulke/yunta/main/install.sh | sh
# or, from a clone already on disk:
#   ./install.sh
#
# Environment variables:
#   YUNTA_VERSION         Pin a release tag (e.g. "v0.1.0") instead of latest.
#   YUNTA_REPOSITORY      GitHub repository as "owner/name" (default: eulke/yunta).
#   YUNTA_INSTALL_DIR     Destination directory (default: ~/.local/bin).
#   YUNTA_INSTALL_WORKER  Set to "1" to also install the standalone `yunta-worker`.

set -eu

REPOSITORY="${YUNTA_REPOSITORY:-eulke/yunta}"
REPO_URL="https://github.com/$REPOSITORY"
API_URL="https://api.github.com/repos/$REPOSITORY"
INSTALL_DIR="${YUNTA_INSTALL_DIR:-$HOME/.local/bin}"
INSTALL_WORKER="${YUNTA_INSTALL_WORKER:-0}"

say() {
    printf '%s\n' "$*"
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || fail "\`$1\` is required to install yunta"
}

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
    Linux)
        case "$arch" in
            x86_64) target="x86_64-unknown-linux-musl" ;;
            aarch64 | arm64) target="aarch64-unknown-linux-musl" ;;
            *) fail "unsupported Linux architecture: $arch" ;;
        esac
        ;;
    Darwin)
        case "$arch" in
            x86_64) target="x86_64-apple-darwin" ;;
            arm64) target="aarch64-apple-darwin" ;;
            *) fail "unsupported macOS architecture: $arch" ;;
        esac
        ;;
    *)
        fail "unsupported platform: $os/$arch (supported: Linux x86_64/aarch64, macOS x86_64/arm64)"
        ;;
esac
say "target: $target"

cleanup_dir=""
cleanup() {
    [ -n "$cleanup_dir" ] && rm -rf "$cleanup_dir"
}
trap cleanup EXIT

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail "need \`sha256sum\` or \`shasum\` to verify the downloaded release"
    fi
}

built_worker=""

try_download() {
    need curl
    need tar

    tag="${YUNTA_VERSION:-}"
    if [ -z "$tag" ]; then
        tag="$(curl -fsS "$API_URL/releases/latest" 2>/dev/null | grep -m1 '"tag_name"' | cut -d'"' -f4)"
        [ -n "$tag" ] || return 1
    fi
    version="${tag#v}"

    asset="yunta-${version}-${target}.tar.gz"
    base_url="$REPO_URL/releases/download/$tag"

    cleanup_dir="$(mktemp -d)"
    if ! curl -fsSL -o "$cleanup_dir/$asset" "$base_url/$asset" 2>/dev/null; then
        return 1
    fi
    if ! curl -fsSL -o "$cleanup_dir/checksums.txt" "$base_url/checksums.txt" 2>/dev/null; then
        return 1
    fi

    expected="$(grep "  *$asset\$" "$cleanup_dir/checksums.txt" | cut -d' ' -f1)"
    [ -n "$expected" ] || fail "checksums.txt for $tag has no entry for $asset; refusing to install an unverifiable binary"
    actual="$(sha256 "$cleanup_dir/$asset")"
    [ "$expected" = "$actual" ] || fail "SHA-256 mismatch for $asset: expected $expected, got $actual"

    say "downloaded and verified: $asset ($tag)"
    tar xzf "$cleanup_dir/$asset" -C "$cleanup_dir"
    built_binary="$cleanup_dir/yunta-${version}-${target}/yunta"
    [ -f "$built_binary" ] || fail "$asset extracted but its yunta binary is missing"

    if [ "$INSTALL_WORKER" = "1" ]; then
        worker_asset="yunta-worker-${version}-${target}.tar.gz"
        if curl -fsSL -o "$cleanup_dir/$worker_asset" "$base_url/$worker_asset" 2>/dev/null; then
            w_expected="$(grep "  *$worker_asset\$" "$cleanup_dir/checksums.txt" | cut -d' ' -f1)"
            [ -n "$w_expected" ] || fail "checksums.txt for $tag has no entry for $worker_asset"
            w_actual="$(sha256 "$cleanup_dir/$worker_asset")"
            [ "$w_expected" = "$w_actual" ] || fail "SHA-256 mismatch for $worker_asset: expected $w_expected, got $w_actual"
            say "downloaded and verified: $worker_asset ($tag)"
            tar xzf "$cleanup_dir/$worker_asset" -C "$cleanup_dir"
            built_worker="$cleanup_dir/yunta-worker-${version}-${target}/yunta-worker"
        fi
    fi
    return 0
}

build_from_source() {
    need cargo

    if [ -f "Cargo.toml" ] && grep -q 'crates/cli' Cargo.toml 2>/dev/null; then
        build_dir="$(pwd)"
    else
        need git
        cleanup_dir="${cleanup_dir:-$(mktemp -d)}"
        build_dir="$cleanup_dir/src"
        say "cloning $REPO_URL ..."
        git clone --depth 1 "$REPO_URL.git" "$build_dir"
    fi

    say "building yunta from source (release profile)..."
    if [ "$INSTALL_WORKER" = "1" ]; then
        (cd "$build_dir" && cargo build --release --locked --bin yunta --bin yunta-worker) \
            || fail "build failed; inspect the compiler output above"
        built_worker="$build_dir/target/release/yunta-worker"
    else
        (cd "$build_dir" && cargo build --release --locked --bin yunta) \
            || fail "build failed; inspect the compiler output above"
    fi

    built_binary="$build_dir/target/release/yunta"
    [ -f "$built_binary" ] || fail "build succeeded but $built_binary is missing"
}

if try_download; then
    :
else
    say "no matching release found; building from source instead"
    build_from_source
fi

mkdir -p "$INSTALL_DIR"
install -m 755 "$built_binary" "$INSTALL_DIR/yunta"
say "installed: $INSTALL_DIR/yunta"

if [ -n "$built_worker" ] && [ -f "$built_worker" ]; then
    install -m 755 "$built_worker" "$INSTALL_DIR/yunta-worker"
    say "installed: $INSTALL_DIR/yunta-worker"
fi

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        say ""
        say "$INSTALL_DIR is not on your PATH. Add this to your shell profile:"
        say ""
        say "    export PATH=\"$INSTALL_DIR:\$PATH\""
        say ""
        ;;
esac

"$INSTALL_DIR/yunta" --version
say ""
say "next: run \`yunta doctor\` to inspect available coding agent CLIs and confinement."
