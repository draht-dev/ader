#!/bin/sh
# Test install.sh and package.sh against a fake release directory served over file://.
# Usage: scripts/test-install.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'chmod -R u+w "$work" 2>/dev/null; rm -rf "$work"' EXIT

failures=0
pass() { echo "ok   - $1"; }
bad() { echo "FAIL - $1" >&2; failures=$((failures + 1)); }

# Fake release: one stub binary packed for every supported target.
stub="$work/ader-stub"
printf '#!/bin/sh\necho "ader 9.9.9"\n' > "$stub"
chmod 755 "$stub"
release="$work/release"
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin; do
    DIST_DIR="$release" "$root/scripts/package.sh" "$target" 9.9.9 "$stub" >/dev/null
done
(
    cd "$release"
    if command -v sha256sum >/dev/null 2>&1; then sha256sum ./*.tar.gz; else shasum -a 256 ./*.tar.gz; fi | sed 's| \./| |' > SHA256SUMS
)
base="file://$release"

run_install() { # run_install <home> [args...]; env ADER_* come from the caller
    home=$1
    shift
    HOME=$home ADER_RELEASE_BASE_URL=$base sh "$root/install.sh" "$@"
}

# 1. Latest, default directory under $HOME.
h="$work/h1"
mkdir -p "$h"
if out=$(run_install "$h" 2>&1) && [ "$("$h/.local/bin/ader" --version)" = "ader 9.9.9" ]; then
    pass "latest installs to \$HOME/.local/bin"
else bad "latest install: $out"; fi

# 2. Pinned version with a leading v, custom directory.
h="$work/h2"
if out=$(ADER_INSTALL_DIR="$h/bin" run_install "$h" v9.9.9 2>&1) && [ -x "$h/bin/ader" ]; then
    pass "pinned version into ADER_INSTALL_DIR"
else bad "pinned install: $out"; fi

# 3. Reinstall over an existing binary.
if out=$(ADER_INSTALL_DIR="$h/bin" run_install "$h" 2>&1) && [ ! -e "$h/bin/.ader.$$" ]; then
    pass "reinstall replaces the binary"
else bad "reinstall: $out"; fi

# 4. Corrupted tarball is rejected and nothing is installed.
corrupt="$work/corrupt"
cp -R "$release" "$corrupt"
for f in "$corrupt"/*.tar.gz; do printf 'x' >> "$f"; done
h="$work/h4"
if out=$(ADER_RELEASE_BASE_URL="file://$corrupt" HOME=$h sh "$root/install.sh" 2>&1); then
    bad "checksum mismatch was accepted"
else
    case "$out" in
    *"checksum mismatch"*)
        if [ -e "$h/.local/bin/ader" ]; then bad "binary installed despite mismatch"; else pass "checksum mismatch rejected"; fi ;;
    *) bad "wrong error for mismatch: $out" ;;
    esac
fi

# 5. Unsupported platforms fail clearly (uname is shadowed).
fake="$work/fakebin"
mkdir -p "$fake"
fake_uname() { # fake_uname <system> <machine>
    {
        echo "#!/bin/sh"
        echo "case \"\$1\" in -s) echo $1;; -m) echo $2;; esac"
    } > "$fake/uname"
    chmod 755 "$fake/uname"
}
for platform in "FreeBSD amd64" "Darwin x86_64" "Linux riscv64"; do
    # shellcheck disable=SC2086 # intentional split into system and machine
    fake_uname $platform
    if out=$(PATH="$fake:$PATH" run_install "$work/h5" 2>&1); then
        bad "$platform was accepted"
    else
        case "$out" in
        *"not supported"* | *"unsupported platform"*) pass "$platform rejected" ;;
        *) bad "$platform: unclear error: $out" ;;
        esac
    fi
done

# 6. A release without a build for this platform.
partial="$work/partial"
mkdir -p "$partial"
grep 'aarch64-apple-darwin' "$release/SHA256SUMS" > "$partial/SHA256SUMS"
fake_uname Linux x86_64
if out=$(PATH="$fake:$PATH" ADER_RELEASE_BASE_URL="file://$partial" HOME="$work/h6" sh "$root/install.sh" 2>&1); then
    bad "missing build accepted"
else
    case "$out" in *"no build for"*) pass "missing build for platform reported" ;; *) bad "missing build: $out" ;; esac
fi

# 7. Unwritable install directory fails without trying sudo.
ro="$work/ro"
mkdir -p "$ro"
chmod 555 "$ro"
if [ "$(id -u)" -eq 0 ]; then
    echo "skip - unwritable directory (running as root)"
elif out=$(ADER_INSTALL_DIR="$ro/bin" run_install "$work/h7" 2>&1); then
    bad "unwritable directory accepted"
else
    case "$out" in *"sudo is never used"*) pass "unwritable directory fails clearly" ;; *) bad "unwritable: $out" ;; esac
fi

# 8. Archive layout from package.sh.
listing=$(tar -tzf "$release/ader-9.9.9-aarch64-apple-darwin.tar.gz")
n=ader-9.9.9-aarch64-apple-darwin
if [ "$(echo "$listing" | wc -l | tr -d " ")" -eq 4 ] && for f in ader LICENSE README.md; do echo "$listing" | grep -qx "$n/$f" || exit 1; done; then
    pass "archive layout"
else bad "archive layout"; fi

[ "$failures" -eq 0 ] || { echo "$failures failure(s)" >&2; exit 1; }
echo "all install tests passed"
