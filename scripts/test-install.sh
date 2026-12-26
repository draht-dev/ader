#!/bin/sh
# Test install.sh and package.sh against a fake release directory served over file://.
# Usage: scripts/test-install.sh
set -eu

# The installer reads these; inherited values could redirect a test run onto a real installation.
unset ADER_INSTALL_DIR ADER_VERSION ADER_RELEASE_BASE_URL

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
if out=$(ADER_INSTALL_DIR="$h/bin" run_install "$h" 2>&1) && [ "$(ls -A "$h/bin")" = "ader" ]; then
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

# 8. The README and its linked guides must work together after extraction.
n=ader-9.9.9-aarch64-apple-darwin
mkdir -p "$work/expected/$n" "$work/unpacked"
cp "$stub" "$work/expected/$n/ader"
cp -R "$root/LICENSE" "$root/README.md" "$root/docs" "$work/expected/$n/"
tar -xzf "$release/$n.tar.gz" -C "$work/unpacked"
if diff -r "$work/expected" "$work/unpacked"; then
    pass "archive layout"
else bad "archive layout"; fi

# Follow local Markdown links and reference definitions in the extracted copy.
if python3 -I - "$work/unpacked/$n" <<'PY'
from pathlib import Path
import re
import sys
from urllib.parse import unquote, urlsplit

root = Path(sys.argv[1]).resolve()
links = re.compile(r'(?:\]\(|^ {0,3}\[[^\]]+\]:)\s*(?:<([^>]+)>|([^\s)]+))', re.M)
broken = False
for page in root.rglob("*.md"):
    for quoted, plain in links.findall(page.read_text(encoding="utf-8")):
        href = quoted or plain
        url = urlsplit(href)
        if url.scheme or url.netloc or not url.path:
            continue
        target = (page.parent / unquote(url.path)).resolve()
        if root not in target.parents or not target.is_file():
            print(f"{page.relative_to(root)} links outside the archive or to a missing file: {href}")
            broken = True
sys.exit(broken)
PY
then pass "offline guide links"
else bad "offline guide links"; fi

# Everything below runs as Linux x86_64.
fake_uname Linux x86_64
sums_name=ader-9.9.9-x86_64-unknown-linux-musl.tar.gz
real_hash=$(awk -v n="$sums_name" '$2 == n { print $1 }' "$release/SHA256SUMS")
fail_install() { # fail_install <description> <expected error fragment> <base dir> [args...]
    desc=$1 want=$2 dir=$3
    shift 3
    if out=$(PATH="$fake:$PATH" ADER_INSTALL_DIR="$work/hx/bin" ADER_RELEASE_BASE_URL="file://$dir" HOME="$work/hx" sh "$root/install.sh" "$@" 2>&1); then
        bad "$desc: was accepted"
    else
        case "$out" in *"$want"*) pass "$desc" ;; *) bad "$desc: wrong error: $out" ;; esac
    fi
}

# 9. Malformed version arguments.
for v in ../x 1.0 '1.0.0/../x' 1.0.0+build 'a b'; do
    fail_install "version '$v' rejected" "invalid version" "$release" "$v"
done

# 10. Malformed manifest entries never name a path or get downloaded.
cp "$release/ader-9.9.9-x86_64-unknown-linux-musl.tar.gz" "$work/evil.tar.gz"
evil_hash=$(awk -v n="$sums_name" '$2 == n { print $1 }' "$release/SHA256SUMS")
mal="$work/mal"
mkdir -p "$mal"
cp "$release"/*.tar.gz "$mal/"
printf '%s  ../evil.tar.gz\n%s  ader-9.9.9-x86_64-unknown-linux-musl.tar.gz/../x\n' "$evil_hash" "$evil_hash" > "$mal/SHA256SUMS"
fail_install "path-like manifest entries ignored" "no build for" "$mal"
printf '%s  %s\n' "$(echo "$real_hash" | cut -c1-63)" "$sums_name" > "$mal/SHA256SUMS"
fail_install "short checksum ignored" "no build for" "$mal"
printf '%s  %s\n' "$(echo "$real_hash" | tr a-f A-F)" "$sums_name" > "$mal/SHA256SUMS"
fail_install "uppercase checksum ignored" "no build for" "$mal"
printf '%s  %s\n%s  %s\n' "$real_hash" "$sums_name" "$(printf '%064d' 0)" "$sums_name" > "$mal/SHA256SUMS"
fail_install "duplicate entries rejected" "exactly one" "$mal"
printf '%s  %s\n%s  ader-9.9.8-x86_64-unknown-linux-musl.tar.gz\n' "$real_hash" "$sums_name" "$(printf '%064d' 0)" > "$mal/SHA256SUMS"
fail_install "two versions make latest ambiguous" "exactly one" "$mal"
if out=$(PATH="$fake:$PATH" ADER_INSTALL_DIR="$work/hy/bin" ADER_RELEASE_BASE_URL="file://$mal" HOME="$work/hy" sh "$root/install.sh" 9.9.9 2>&1); then
    pass "pinned version selects its own entry"
else bad "pinned among two versions: $out"; fi

# 11. Only https:// and file:// bases; curl is told to stay on HTTPS across redirects.
for url in http://example.invalid/r ftp://example.invalid/r example.invalid/r; do
    if out=$(PATH="$fake:$PATH" ADER_RELEASE_BASE_URL=$url HOME="$work/hx" sh "$root/install.sh" 2>&1); then
        bad "$url accepted"
    else
        case "$out" in *"only https:// and file://"*) pass "$url refused" ;; *) bad "$url: $out" ;; esac
    fi
done
spy="$work/spy"
mkdir -p "$spy"
{
    echo "#!/bin/sh"
    echo "echo \"\$*\" >> \"$work/curl.log\""
    echo "exit 1"
} > "$spy/curl"
chmod 755 "$spy/curl"
PATH="$spy:$fake:$PATH" ADER_RELEASE_BASE_URL=https://example.invalid/r HOME="$work/hx" sh "$root/install.sh" >/dev/null 2>&1 || true
if grep -q -e "--proto =https" "$work/curl.log" && grep -q -e "--proto-redir =https" "$work/curl.log" && grep -q -e "--tlsv1.2" "$work/curl.log"; then
    pass "curl restricted to https and tls 1.2"
else bad "curl flags: $(cat "$work/curl.log" 2>/dev/null)"; fi

# 12. A binary that does not run must not replace a working one; staging files are cleaned up.
broken="$work/broken"
mkdir -p "$broken/src"
printf '#!/bin/sh\nexit 1\n' > "$broken/src/ader"
DIST_DIR="$broken" "$root/scripts/package.sh" x86_64-unknown-linux-musl 9.9.9 "$broken/src/ader" >/dev/null
(
    cd "$broken"
    if command -v sha256sum >/dev/null 2>&1; then sha256sum ./*.tar.gz; else shasum -a 256 ./*.tar.gz; fi | sed 's| \./| |' > SHA256SUMS
)
bin="$work/hz/bin"
mkdir -p "$bin"
printf '#!/bin/sh\necho "ader old"\n' > "$bin/ader"
chmod 755 "$bin/ader"
if PATH="$fake:$PATH" ADER_INSTALL_DIR="$bin" ADER_RELEASE_BASE_URL="file://$broken" HOME="$work/hz" sh "$root/install.sh" >/dev/null 2>&1; then
    bad "non-running binary accepted"
elif [ "$("$bin/ader")" = "ader old" ] && [ "$(ls -A "$bin")" = "ader" ]; then
    pass "failing binary leaves the old one and no staging files"
else bad "old binary replaced or staging left: $(ls -A "$bin")"; fi

# 13. An existing directory at the destination is an error, and a good install leaves no staging files.
mkdir -p "$work/hx/bin/ader"
fail_install "directory at destination rejected" "is a directory" "$release"
if out=$(PATH="$fake:$PATH" ADER_INSTALL_DIR="$work/hs/bin" ADER_RELEASE_BASE_URL="$base" HOME="$work/hs" sh "$root/install.sh" 2>&1) && [ "$(ls -A "$work/hs/bin")" = "ader" ]; then
    pass "no staging files after install"
else bad "staging files: $(ls -A "$work/hs/bin")"; fi

# 14. Archives are reproducible regardless of source mtimes and build directory.
mkdir -p "$work/r1" "$work/r2"
cp "$stub" "$work/r1/a"
cp "$stub" "$work/r2/a"
touch -t 202001010000 "$work/r1/a"
DIST_DIR="$work/r1" "$root/scripts/package.sh" t 1.0.0 "$work/r1/a" >/dev/null
sleep 1
touch "$work/r2/a"
DIST_DIR="$work/r2" "$root/scripts/package.sh" t 1.0.0 "$work/r2/a" >/dev/null
if cmp -s "$work/r1/ader-1.0.0-t.tar.gz" "$work/r2/ader-1.0.0-t.tar.gz"; then pass "reproducible archive"; else bad "archives differ"; fi

# 15. verify-binary.sh fails closed (file and otool are faked).
vb="$root/scripts/verify-binary.sh"
vfake="$work/vfake"
mkdir -p "$vfake"
fake_tool() { # fake_tool <name> <stdout> <exit status>
    {
        echo "#!/bin/sh"
        echo "echo '$2'"
        echo "exit $3"
    } > "$vfake/$1"
    chmod 755 "$vfake/$1"
}
expect_verify() { # expect_verify <ok|fail> <description> <target> [binary]
    if PATH="$vfake:$PATH" sh "$vb" "$3" "${4:-$stub}" >/dev/null 2>&1; then got=ok; else got=fail; fi
    if [ "$got" = "$1" ]; then pass "verify: $2"; else bad "verify: $2 (got $got)"; fi
}
fake_tool file "x: ELF 64-bit LSB executable, x86-64, statically linked, stripped" 0
expect_verify ok "x86_64 static stripped" x86_64-unknown-linux-musl
expect_verify fail "x86_64 binary rejected for aarch64 target" aarch64-unknown-linux-musl
fake_tool file "x: ELF 64-bit LSB pie executable, x86-64, dynamically linked, stripped" 0
expect_verify fail "dynamic binary rejected" x86_64-unknown-linux-musl
fake_tool file "x: ELF 64-bit LSB executable, x86-64, statically linked, not stripped" 0
expect_verify fail "unstripped binary rejected" x86_64-unknown-linux-musl
fake_tool file "x: ELF 64-bit LSB executable, ARM aarch64, statically linked, stripped" 0
expect_verify ok "aarch64 static stripped" aarch64-unknown-linux-musl
fake_tool file "x: Mach-O 64-bit executable arm64" 0
# A thin arm64 header, two load commands, and a SHA-256 CodeDirectory covering
# one full page and a short last page. The newer target has valid hashes too.
mkdir -p "$work/macho"
python3 -I - "$work/macho" <<'PY'
import hashlib
import sys
from pathlib import Path
from struct import pack

work = Path(sys.argv[1])

def macho(minos, slots=2, signed=True):
    limit = 4096 + 16
    length = 20 + 48 + 32 * slots if signed else 0
    header = pack("<8I", 0xFEEDFACF, 0x0100000C, 0, 2, 2, 40, 0, 0)
    build = pack("<6I", 0x32, 24, 1, minos, 27 << 16, 0)
    signature = pack("<4I", 0x1D, 16, limit, length)
    data = (header + build + signature).ljust(limit, b"\x00")
    if not signed:
        return data
    blob = pack(">5I", 0xFADE0CC0, length, 1, 0, 20)
    directory = pack(">9I4BI", 0xFADE0C02, length - 20, 0x20001, 2, 48, 44,
                     0, slots, limit, 32, 2, 0, 12, 0) + b"app\x00"
    hashes = b"".join(hashlib.sha256(data[i * 4096:(i + 1) * 4096]).digest() for i in range(slots))
    return data + blob + directory + hashes

target = 11 << 16
image = macho(target)
(work / "mac").write_bytes(image)
(work / "newer").write_bytes(macho(target + 1))
(work / "unsigned").write_bytes(pack("<8I", 0xFEEDFACF, 0x0100000C, 0, 2, 1, 24, 0, 0) + image[32:56])
(work / "empty").write_bytes(macho(target, signed=False))
(work / "partial").write_bytes(macho(target, slots=1))
damaged = bytearray(image)
damaged[4096] ^= 1
(work / "damaged").write_bytes(damaged)
PY
fake_tool uname Darwin 0
fake_tool otool "ignored header
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)
	/System/Library/Frameworks/Security.framework/Security (compatibility version 1.0.0)" 0
expect_verify ok "macOS system libraries only" aarch64-apple-darwin "$work/macho/mac"
expect_verify fail "native build requires newer macOS" aarch64-apple-darwin "$work/macho/newer"
fake_tool uname Linux 0
export LLVM_OBJDUMP="$vfake/otool"
expect_verify ok "cross-built signed Mach-O with system libraries" aarch64-apple-darwin "$work/macho/mac"
expect_verify fail "cross-build requires newer macOS" aarch64-apple-darwin "$work/macho/newer"
expect_verify fail "single changed byte in last page" aarch64-apple-darwin "$work/macho/damaged"
expect_verify fail "page missing from signature" aarch64-apple-darwin "$work/macho/partial"
fake_tool otool "ignored header
	/opt/homebrew/lib/libfoo.dylib (compatibility version 1.0.0)" 0
expect_verify fail "macOS non-system library rejected" aarch64-apple-darwin "$work/macho/mac"
fake_tool otool "" 1
expect_verify fail "failing library inspection rejected" aarch64-apple-darwin "$work/macho/mac"
fake_tool otool "ignored header" 0
expect_verify fail "empty library listing rejected" aarch64-apple-darwin "$work/macho/mac"
fake_tool otool "ignored header
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)" 0
expect_verify fail "unsigned Mach-O rejected" aarch64-apple-darwin "$work/macho/unsigned"
expect_verify fail "empty code signature rejected" aarch64-apple-darwin "$work/macho/empty"

# 16. Version syntax follows SemVer 2.0.0; a pin never degrades to "latest".
for v in 01.0.0 1.02.3 1.2.3-. 1.2.3-x..y 1.2.3-01 1.2.3-rc. 1.2.3-.rc v '1.2.3
' '1.2.3
x'; do
    fail_install "version '$(printf '%s' "$v" | tr '\n' '~')' rejected" "invalid version" "$release" "$v"
done
for v in 1.2.3 1.2.3-rc.1 1.2.3-0 1.2.3-0a 1.2.3-x-y.7 10.20.30; do
    fail_install "version '$v' accepted by validation" "no build for" "$release" "$v"
done

# make_release <dir> <version> <ader contents>: a one-target release around a custom binary.
make_release() {
    mkdir -p "$1/src"
    printf '%s' "$3" > "$1/src/ader"
    DIST_DIR="$1" "$root/scripts/package.sh" x86_64-unknown-linux-musl "$2" "$1/src/ader" >/dev/null
    (
        cd "$1"
        if command -v sha256sum >/dev/null 2>&1; then sha256sum ./*.tar.gz; else shasum -a 256 ./*.tar.gz; fi | sed 's| \./| |' > SHA256SUMS
    )
}
# expect_kept <description> <release dir> <expected error fragment>: the old binary must survive.
expect_kept() {
    bin="$work/keep/bin"
    rm -rf "$work/keep"
    mkdir -p "$bin"
    printf '#!/bin/sh\necho "ader old"\n' > "$bin/ader"
    chmod 755 "$bin/ader"
    if out=$(PATH="$fake:$PATH" ADER_INSTALL_DIR="$bin" ADER_RELEASE_BASE_URL="file://$2" HOME="$work/keep" sh "$root/install.sh" 2>&1); then
        bad "$1: accepted"
    elif [ "$("$bin/ader")" != "ader old" ] || [ "$(ls -A "$bin")" != "ader" ]; then
        bad "$1: old binary replaced or staging left"
    else
        case "$out" in *"$3"*) pass "$1" ;; *) bad "$1: wrong error: $out" ;; esac
    fi
}

# 17. The staged binary must be non-empty and report exactly the archive's version.
make_release "$work/empty" 9.9.9 ""
expect_kept "zero-byte binary rejected" "$work/empty" "non-empty"
make_release "$work/wrongver" 9.9.9 '#!/bin/sh
echo "ader 1.0.0"
'
expect_kept "wrong version output rejected" "$work/wrongver" "expected 'ader 9.9.9'"
make_release "$work/noise" 9.9.9 '#!/bin/sh
echo "something else"
'
expect_kept "unrelated output rejected" "$work/noise" "expected 'ader 9.9.9'"

# 17b. An empty pin (argument or ADER_VERSION) never means "latest" and keeps the old binary.
expect_kept_args() { # expect_kept_args <description> <expected error fragment> <VAR=value|-> [args...]
    desc=$1 want=$2 extra=$3
    shift 3
    [ "$extra" != - ] || extra=ADER_UNUSED=
    bin="$work/keep2/bin"
    rm -rf "$work/keep2"
    mkdir -p "$bin"
    printf '#!/bin/sh\necho "ader old"\n' > "$bin/ader"
    chmod 755 "$bin/ader"
    if out=$(env PATH="$fake:$PATH" ADER_INSTALL_DIR="$bin" ADER_RELEASE_BASE_URL="file://$release" HOME="$work/keep2" "$extra" sh "$root/install.sh" "$@" 2>&1); then
        bad "$desc: accepted"
    elif [ "$("$bin/ader")" != "ader old" ]; then
        bad "$desc: old binary replaced"
    else
        case "$out" in *"$want"*) pass "$desc" ;; *) bad "$desc: wrong error: $out" ;; esac
    fi
}
expect_kept_args "empty VERSION argument rejected" "argument is empty" - ""
expect_kept_args "empty ADER_VERSION rejected" "ADER_VERSION is set but empty" ADER_VERSION=
# Non-ASCII prerelease identifiers are invalid SemVer in every locale.
for loc in C.UTF-8 en_US.UTF-8; do
    LC_ALL=$loc fail_install "non-ASCII prerelease rejected under LC_ALL=$loc" "invalid version" "$release" "$(printf '1.2.3-caf\303\251')"
done

# 18. SIGHUP removes the temporary directory.
hup_tmp="$work/hup-tmp"
mkdir -p "$hup_tmp"
{
    echo "#!/bin/sh"
    echo "sleep 2"
    echo "exit 1"
} > "$spy/curl"
TMPDIR="$hup_tmp" PATH="$spy:$fake:$PATH" ADER_RELEASE_BASE_URL=https://example.invalid/r HOME="$work/hx" sh "$root/install.sh" >/dev/null 2>&1 &
hup_pid=$!
sleep 1
kill -HUP "$hup_pid"
wait "$hup_pid" 2>/dev/null || true
if [ -z "$(ls -A "$hup_tmp")" ]; then pass "SIGHUP cleans up"; else bad "SIGHUP left $(ls -A "$hup_tmp")"; fi

# 19. Archives do not depend on the time zone.
mkdir -p "$work/tz1" "$work/tz2"
TZ=America/Los_Angeles DIST_DIR="$work/tz1" "$root/scripts/package.sh" t 1.0.0 "$stub" >/dev/null
TZ=Asia/Tokyo DIST_DIR="$work/tz2" "$root/scripts/package.sh" t 1.0.0 "$stub" >/dev/null
if cmp -s "$work/tz1/ader-1.0.0-t.tar.gz" "$work/tz2/ader-1.0.0-t.tar.gz"; then pass "archive independent of TZ"; else bad "archive depends on TZ"; fi

# 20. Feed the workflow's version step the relevant part of cargo metadata, then install
# the resulting prerelease through the same file:// path as a downloaded GitHub release.
plan() {
    printf '{"packages":[{"name":"ader","version":"%s"}]}\n' "$1" |
        GITHUB_REF_TYPE="${3:-tag}" GITHUB_REF_NAME="$2" python3 "$root/scripts/release-plan.py"
}
alpha=0.1.0-alpha.1
plan "$alpha" "v$alpha" > "$work/plan"
version=$(sed -n 's/^version=//p' "$work/plan")
if [ "$version" = "$alpha" ] && grep -qx 'prerelease=true' "$work/plan"; then
    pass "matching prerelease tag selects the self-hosted build"
else bad "wrong prerelease plan"; fi
make_release "$work/alpha" "$version" '#!/bin/sh
echo "ader 0.1.0-alpha.1"
'
if out=$(PATH="$fake:$PATH" ADER_INSTALL_DIR="$work/alpha-bin" ADER_RELEASE_BASE_URL="file://$work/alpha" \
    sh "$root/install.sh" "v$alpha" 2>&1) && [ "$("$work/alpha-bin/ader" --version)" = "ader $alpha" ]; then
    pass "packaged prerelease installs by tag"
else bad "prerelease install: $out"; fi
if plan "$alpha" v0.1.0 >/dev/null 2>&1 || plan 1.0.0+build v1.0.0+build >/dev/null 2>&1; then
    bad "release accepted mismatched tag or build metadata"
else pass "release rejects mismatched tag and build metadata"; fi
plan "$alpha" main branch > "$work/dispatch"
if cmp -s "$work/plan" "$work/dispatch"; then
    pass "branch rehearsals select the same prerelease build as tag pushes"
else bad "prerelease plan differs for dispatch"; fi
plan 0.1.0 v0.1.0 > "$work/plan"
if grep -qx 'prerelease=false' "$work/plan" &&
    [ "$(grep '^targets=' "$work/plan")" = "$(grep '^targets=' "$work/dispatch")" ] &&
    grep -q 'aarch64-apple-darwin' "$work/plan" &&
    grep -q x86_64-unknown-linux-musl "$work/plan" && grep -q aarch64-unknown-linux-musl "$work/plan"; then
    pass "both paths require the same three targets, stable selects native checks"
else bad "wrong stable plan"; fi

# 21. The suite itself ignores a real installation's environment (nested run with hostile values).
if [ -z "${ADER_TEST_NESTED:-}" ]; then
    sentinel="$work/sentinel"
    mkdir -p "$sentinel"
    if out=$(ADER_TEST_NESTED=1 ADER_INSTALL_DIR="$sentinel" ADER_VERSION=0.0.0 ADER_RELEASE_BASE_URL=http://example.invalid sh "$0" 2>&1) && [ -z "$(ls -A "$sentinel")" ]; then
        pass "suite ignores inherited ADER_* variables"
    else bad "suite touched or was broken by inherited ADER_* variables: $out"; fi
fi

[ "$failures" -eq 0 ] || { echo "$failures failure(s)" >&2; exit 1; }
echo "all install tests passed"
