#!/bin/sh
# Pack one built binary as dist/ader-<version>-<target>.tar.gz (top directory ader-<version>-<target>/).
# The archive is reproducible: sorted entries, fixed owner, mode and mtime, no gzip timestamp.
# Usage: scripts/package.sh <target> <version> <path-to-ader-binary>
set -eu

[ "$#" -eq 3 ] || { echo "usage: $0 <target> <version> <binary>" >&2; exit 2; }
target=$1
version=$2
binary=$3

# touch -t and bsdtar read the local time zone; pin it so the archive does not depend on it.
export TZ=UTC0

name="ader-$version-$target"
root=$(cd "$(dirname "$0")/.." && pwd)
dist=${DIST_DIR:-$root/dist}
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/$name" "$dist"
cp "$binary" "$stage/$name/ader"
cp -R "$root/LICENSE" "$root/README.md" "$root/docs" "$stage/$name/"
find "$stage/$name" -type d -exec chmod 755 {} +
find "$stage/$name" -type f -exec chmod 644 {} +
chmod 755 "$stage/$name/ader"
find "$stage/$name" -exec touch -t 200001010000 {} +

# GNU tar and bsdtar (macOS) spell the owner and ordering options differently.
if tar --version 2>/dev/null | grep -q 'GNU tar'; then
    tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime='2000-01-01 00:00:00 UTC' -cf "$stage/a.tar" "$name"
else
    # Give bsdtar the complete sorted list and disable directory recursion.
    (cd "$stage" && find "$name" -print > entries && LC_ALL=C sort entries > sorted &&
        tar --uid 0 --gid 0 --numeric-owner -n -cf a.tar -T sorted)
fi
gzip -n -9 < "$stage/a.tar" > "$dist/$name.tar.gz"
echo "$dist/$name.tar.gz"
