#!/bin/sh
# Install ader from a GitHub release.
#
#   curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
#     https://github.com/draht-dev/ader/releases/latest/download/install.sh | sh
#   sh install.sh [VERSION]          # e.g. 0.1.0 or v0.1.0; default: latest release
#
# Environment:
#   ADER_INSTALL_DIR        target directory (default: $HOME/.local/bin); never uses sudo
#   ADER_VERSION            same as the VERSION argument
#   ADER_RELEASE_BASE_URL   directory holding SHA256SUMS and the tarballs; must be https:// or
#                           file:// (for a directory fetched with `gh release download`)
set -eu
# Character classes in the version patterns must mean ASCII, whatever the caller's locale.
LC_ALL=C
export LC_ALL

repo_url="https://github.com/draht-dev/ader"
# Release naming convention: ader-<semver>-<target>.tar.gz with SemVer 2.0.0 versions: numeric
# identifiers without leading zeros, non-empty prerelease identifiers, no build metadata (+x).
num_re='(0|[1-9][0-9]*)'
pre_id_re='(0|[1-9][0-9]*|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)'
semver_re="$num_re\\.$num_re\\.$num_re(-$pre_id_re(\\.$pre_id_re)*)?"

err() { echo "install.sh: $*" >&2; exit 1; }

# An explicitly given but empty version (argument or ADER_VERSION) is an error, never "latest":
# an empty variable in an automated pinned install must not upgrade silently.
if [ $# -ge 1 ]; then
    [ -n "$1" ] || err "invalid version: the VERSION argument is empty"
    raw_version=$1
elif [ -n "${ADER_VERSION+set}" ]; then
    [ -n "$ADER_VERSION" ] || err "invalid version: ADER_VERSION is set but empty"
    raw_version=$ADER_VERSION
else
    raw_version=
fi
version=${raw_version#v}
case "$raw_version" in
*"
"*) err "invalid version: contains a newline" ;;
esac
# An explicitly given but empty pin (e.g. a bare "v") must not silently mean "latest".
if [ -n "$raw_version" ] && [ -z "$version" ]; then err "invalid version '$raw_version'"; fi
if [ -n "$version" ]; then
    printf '%s\n' "$version" | grep -Eq "^$semver_re\$" || err "invalid version '$version' (expected e.g. 0.1.0)"
fi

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

command -v curl >/dev/null 2>&1 || err "curl is required"
case "$base" in
https://*)
    # Neither the first request nor any redirect may leave HTTPS.
    fetch() { curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"; }
    ;;
file://*)
    fetch() { curl --proto '=file' -fsS -o "$2" "$1"; }
    ;;
*) err "refusing to download from '$base': only https:// and file:// are allowed" ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | awk '{print $1}'; }
else
    err "need sha256sum or shasum"
fi

tmp=$(mktemp -d)
stage=
cleanup() {
    rm -rf "$tmp"
    [ -z "$stage" ] || rm -f "$stage"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || err "could not download $base/SHA256SUMS"

# Only lines of the exact form "<64 hex>  ader-<semver>-<target>.tar.gz" count; anything else in
# the manifest is ignored, so a crafted entry can never name a path.
entries=$(grep -E "^[0-9a-f]{64}  ader-$semver_re-$target\\.tar\\.gz\$" "$tmp/SHA256SUMS" || true)
if [ -n "$version" ]; then
    entries=$(printf '%s\n' "$entries" | awk -v n="ader-$version-$target.tar.gz" '$2 == n')
fi
count=$(printf '%s' "$entries" | grep -c . || true)
[ "$count" -ne 0 ] || err "the release has no build for $target${version:+ $version}"
[ "$count" -eq 1 ] || err "SHA256SUMS lists $count builds for $target; expected exactly one"
expected=${entries%% *}
tarball=${entries##* }
dir=${tarball%.tar.gz}
# The version of the archive actually selected (also correct for "latest").
archive_version=${dir#ader-}
archive_version=${archive_version%-"$target"}

archive="$tmp/ader.tar.gz"
fetch "$base/$tarball" "$archive" || err "could not download $base/$tarball"
actual=$(sha256 "$archive")
[ "$actual" = "$expected" ] || err "checksum mismatch for $tarball (expected $expected, got $actual)"

mkdir "$tmp/x"
tar -xzf "$archive" -C "$tmp/x" "$dir/ader" || err "could not extract $tarball"
[ -f "$tmp/x/$dir/ader" ] && [ ! -L "$tmp/x/$dir/ader" ] && [ -s "$tmp/x/$dir/ader" ] || err "$tarball does not contain a non-empty regular file $dir/ader"

dest=${ADER_INSTALL_DIR:-$HOME/.local/bin}
[ ! -d "$dest/ader" ] || err "$dest/ader is a directory; remove it or choose another ADER_INSTALL_DIR"
mkdir -p "$dest" || err "cannot create $dest (set ADER_INSTALL_DIR to a writable directory; sudo is never used)"
[ -w "$dest" ] || err "$dest is not writable (set ADER_INSTALL_DIR to a writable directory; sudo is never used)"

# Stage inside the destination so the final rename is atomic, and prove the new binary runs
# before it replaces a working one.
stage=$(mktemp "$dest/.ader.XXXXXX") || err "cannot create a staging file in $dest"
cp "$tmp/x/$dir/ader" "$stage"
chmod 755 "$stage"
installed=$("$stage" --version) || err "the downloaded binary does not run on this system; $dest/ader was left unchanged"
[ "$installed" = "ader $archive_version" ] || err "the downloaded binary reports '$installed', expected 'ader $archive_version'; $dest/ader was left unchanged"
mv -f "$stage" "$dest/ader"
stage=

echo "installed $installed to $dest/ader"
case ":$PATH:" in
*":$dest:"*) ;;
*) echo "note: $dest is not on your PATH" >&2 ;;
esac
