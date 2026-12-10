#!/usr/bin/env bash
# Renders Homebrew's `Formula/yunta.rb` from a release version and its
# `checksums.txt`. Writes the formula to stdout so callers decide where
# to place or compare it.
#
# Usage:
#   scripts/render-homebrew-formula.sh <version> <checksums-file> [repository]

set -euo pipefail

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  echo "usage: $0 <version> <checksums-file> [repository]" >&2
  exit 2
fi

version="$1"
checksums="$2"
repo="${3:-eulke/yunta}"

if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: version '$version' is not X.Y.Z" >&2
  exit 1
fi

if [ ! -f "$checksums" ]; then
  echo "error: checksums file '$checksums' does not exist" >&2
  exit 1
fi

if [[ ! "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]]; then
  echo "error: repository '$repo' is not owner/name" >&2
  exit 1
fi

digest_for() {
  local target="$1"
  local asset="yunta-${version}-${target}.tar.gz"
  local digest
  digest="$(awk -v asset="$asset" '$2 == asset { print $1; exit }' "$checksums")"
  if [[ ! "$digest" =~ ^[0-9a-f]{64}$ ]]; then
    echo "error: missing or invalid SHA-256 digest for $asset in $checksums" >&2
    exit 1
  fi
  printf '%s' "$digest"
}

sha_macos_arm="$(digest_for aarch64-apple-darwin)"
sha_macos_intel="$(digest_for x86_64-apple-darwin)"
sha_linux_arm="$(digest_for aarch64-unknown-linux-musl)"
sha_linux_intel="$(digest_for x86_64-unknown-linux-musl)"

base_url="https://github.com/${repo}/releases/download/v${version}"

cat <<EOF
class Yunta < Formula
  desc "Deterministic workflow engine for software teams working with coding agents"
  homepage "https://github.com/${repo}"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "${base_url}/yunta-${version}-aarch64-apple-darwin.tar.gz"
      sha256 "${sha_macos_arm}"
    end

    on_intel do
      url "${base_url}/yunta-${version}-x86_64-apple-darwin.tar.gz"
      sha256 "${sha_macos_intel}"
    end
  end

  on_linux do
    on_arm do
      url "${base_url}/yunta-${version}-aarch64-unknown-linux-musl.tar.gz"
      sha256 "${sha_linux_arm}"
    end

    on_intel do
      url "${base_url}/yunta-${version}-x86_64-unknown-linux-musl.tar.gz"
      sha256 "${sha_linux_intel}"
    end
  end

  def install
    bin.install "yunta"
    generate_completions_from_executable(bin/"yunta", "completions")
  end

  test do
    assert_match "yunta #{version}", shell_output("#{bin}/yunta --version")
    assert_match "event.schema.json", shell_output("#{bin}/yunta schema")
  end
end
EOF
