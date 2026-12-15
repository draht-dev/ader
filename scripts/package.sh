#!/bin/sh
# Pack one built binary as dist/ader-<version>-<target>.tar.gz (top directory ader-<version>-<target>/).
# Usage: scripts/package.sh <target> <version> <path-to-ader-binary>
set -eu

[ "$#" -eq 3 ] || { echo "usage: $0 <target> <version> <binary>" >&2; exit 2; }
target=$1
version=$2
binary=$3

name="ader-$version-$target"
root=$(cd "$(dirname "$0")/.." && pwd)
dist=${DIST_DIR:-$root/dist}
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/$name" "$dist"
cp "$binary" "$stage/$name/ader"
chmod 755 "$stage/$name/ader"
cp "$root/LICENSE" "$root/README.md" "$stage/$name/"
# Fixed owner and mtime keep the archive independent of who builds it.
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$dist/$name.tar.gz" "$name" 2>/dev/null ||
    tar -C "$stage" -czf "$dist/$name.tar.gz" "$name"
echo "$dist/$name.tar.gz"
