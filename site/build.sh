#!/bin/sh
# Build the two public files from a release checkout, without touching the root installer.
set -eu
cd "$(dirname "$0")/.."
dest=${1:?pass an output directory relative to the project root or an absolute path}
version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml)
test -n "$version"
grep -Fq "releases/tag/v$version" site/index.html || { echo "Update the release link in site/index.html" >&2; exit 1; }
mkdir -p "$dest"
cp site/index.html "$dest/index.html"
# GitHub's Latest excludes prereleases. Keep CLI arguments and ADER_VERSION overrides.
sed -e "s/^    raw_version=$/    raw_version=$version/" \
    -e "s/default: latest release/default: $version/" install.sh > "$dest/install.sh"
grep -Fxq "    raw_version=$version" "$dest/install.sh"
sh -n "$dest/install.sh"
