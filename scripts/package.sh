#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

if [[ $# -gt 1 ]]; then
  echo "Usage: $0 [<arch>-unknown-linux-<gnu|musl|gnueabihf|musleabihf>]" >&2
  exit 2
fi

target="${1:-x86_64-unknown-linux-gnu}"
if [[ ! "$target" =~ ^[a-z0-9_]+-unknown-linux-(gnu|musl|gnueabihf|musleabihf)$ ]]; then
  echo "Expected a Rust *-unknown-linux-* target; got: $target" >&2
  exit 2
fi

rustup target add "$target"
# Override CARGO (e.g. CARGO=cross) or configure the linker for cross builds.
build_dir="$PWD/target"
"${CARGO:-cargo}" build --locked --release --target "$target" --target-dir "$build_dir"

name="obsidian-notifier-$target"
mkdir -p dist
staging="$(mktemp -d)"
trap 'rm -rf -- "$staging"' EXIT
mkdir -p "$staging/$name"
install -m 0755 "$build_dir/$target/release/obsidian-notifier" "$staging/$name/obsidian-notifier"
install -m 0644 deploy/obsidian-notifier.service config.example.yaml README.md sql/schema.sql "$staging/$name/"
tar -czf "dist/$name.tar.gz" -C "$staging" "$name"
echo "dist/$name.tar.gz"
