#!/bin/sh
# Install ader from a GitHub release.
#
#   curl -fsSL https://github.com/draht-dev/ader/releases/latest/download/install.sh | sh
#   sh install.sh [VERSION]          # e.g. 0.1.0 or v0.1.0; default: latest release
#
# Environment:
#   ADER_INSTALL_DIR        target directory (default: $HOME/.local/bin); never uses sudo
#   ADER_VERSION            same as the VERSION argument
#   ADER_RELEASE_BASE_URL   directory URL holding SHA256SUMS and the tarballs (file:// works with
#                           curl); overrides the GitHub release location
set -eu

repo_url="https://github.com/draht-dev/ader"

err() { echo "install.sh: $*" >&2; exit 1; }

version=${1:-${ADER_VERSION:-}}
version=${version#v}

os=$(uname -s)
arch=$(uname -m)
case "$os/$arch" in
Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-musl ;;
Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-musl ;;
Darwin/arm64) target=aarch64-apple-darwin ;;
Darwin/x86_64) err "macOS on Intel (x86_64) is not supported; only Apple silicon (arm64) is built" ;;
*) err "unsupported platform $os/$arch; supported: Linux x86_64, Linux arm64, macOS arm64" ;;
esac

if [ -n "${ADER_RELEASE_BASE_URL:-}" ]; then
    base=${ADER_RELEASE_BASE_URL%/}
elif [ -n "$version" ]; then
    base="$repo_url/releases/download/v$version"
else
    base="$repo_url/releases/latest/download"
fi

if command -v curl >/dev/null 2>&1; then
    fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    fetch() { wget -q -O "$2" "$1"; }
else
    err "need curl or wget"
fi

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | awk '{print $1}'; }
else
    err "need sha256sum or shasum"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM

fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || err "could not download $base/SHA256SUMS"

# The tarball name carries the version, so for "latest" it is read from SHA256SUMS.
if [ -n "$version" ]; then
    tarball="ader-$version-$target.tar.gz"
else
    tarball=$(awk -v t="-$target.tar.gz" '{ n = $2; if (length(n) > length(t) && substr(n, length(n) - length(t) + 1) == t) print n }' "$tmp/SHA256SUMS" | head -n 1)
fi
[ -n "$tarball" ] || err "the release has no build for $target"

expected=$(awk -v n="$tarball" '$2 == n { print $1 }' "$tmp/SHA256SUMS")
[ -n "$expected" ] || err "$tarball is not listed in SHA256SUMS"

fetch "$base/$tarball" "$tmp/$tarball" || err "could not download $base/$tarball"
actual=$(sha256 "$tmp/$tarball")
[ "$actual" = "$expected" ] || err "checksum mismatch for $tarball (expected $expected, got $actual)"

dir=${tarball%.tar.gz}
tar -xzf "$tmp/$tarball" -C "$tmp" "$dir/ader" || err "could not extract $tarball"

dest=${ADER_INSTALL_DIR:-$HOME/.local/bin}
mkdir -p "$dest" || err "cannot create $dest (set ADER_INSTALL_DIR to a writable directory; sudo is never used)"
[ -w "$dest" ] || err "$dest is not writable (set ADER_INSTALL_DIR to a writable directory; sudo is never used)"
# Copy to a temporary name first so a running ader is replaced atomically.
cp "$tmp/$dir/ader" "$dest/.ader.$$"
chmod 755 "$dest/.ader.$$"
mv -f "$dest/.ader.$$" "$dest/ader"

echo "installed $("$dest/ader" --version) to $dest/ader"
case ":$PATH:" in
*":$dest:"*) ;;
*) echo "note: $dest is not on your PATH" >&2 ;;
esac
