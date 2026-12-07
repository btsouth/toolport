#!/usr/bin/env bash
# Package a built toolport-gateway as the standalone Linux release asset.
# Usage: scripts/package-gateway-tarball.sh <path/to/toolport-gateway> <outdir>
# Writes <outdir>/toolport-gateway-linux-x86_64.tar.gz (the binary, mode 755, and
# LICENSE at the archive root) and a .sha256 next to it that `sha256sum -c` reads.
set -euo pipefail

bin="${1:?usage: $0 <toolport-gateway binary> <outdir>}"
outdir="${2:?usage: $0 <toolport-gateway binary> <outdir>}"
name=toolport-gateway-linux-x86_64.tar.gz
root="$(cd "$(dirname "$0")/.." && pwd)"

# The asset name promises x86_64 Linux; refuse anything else.
file -b "$bin" | grep -q '^ELF 64-bit LSB .*x86-64' || {
  echo "error: $bin is not an x86-64 ELF binary: $(file -b "$bin")" >&2
  exit 1
}
"$bin" --version

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
install -m 755 "$bin" "$stage/toolport-gateway"
install -m 644 "$root/LICENSE" "$stage/LICENSE"

mkdir -p "$outdir"
tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner \
  -czf "$outdir/$name" toolport-gateway LICENSE
(cd "$outdir" && sha256sum "$name" >"$name.sha256" && sha256sum -c "$name.sha256")
tar -tvzf "$outdir/$name"
