#!/bin/sh
# Check a release binary: linkage for its target and, when it runs on this host, startup time.
# Usage: scripts/verify-binary.sh <target> <binary> [--run]
# --run executes the binary (only valid for targets this host can run).
# Environment: STARTUP_RUNS (default 200), STARTUP_MAX_MS (default 20).
set -eu

[ "$#" -ge 2 ] || { echo "usage: $0 <target> <binary> [--run]" >&2; exit 2; }
target=$1
binary=$2
run=${3:-}

fail() { echo "verify-binary: $*" >&2; exit 1; }

# Inspection failures must fail the check, so every tool output is captured on its own.
[ -f "$binary" ] || fail "$binary does not exist"
info=$(file -L "$binary") || fail "file(1) failed on $binary"
echo "$info"

case "$target" in
x86_64-*) want_arch="x86-64" ;;
aarch64-unknown-linux-*) want_arch="ARM aarch64" ;;
aarch64-apple-darwin) want_arch="arm64" ;;
*) fail "unknown target $target" ;;
esac
case "$info" in
*"$want_arch"*) ;;
*) fail "$binary is not built for $target (file says: $info)" ;;
esac

case "$target" in
*-linux-musl)
    case "$info" in
    *ELF*) ;;
    *) fail "$binary is not an ELF binary" ;;
    esac
    case "$info" in
    *"statically linked"* | *"static-pie linked"*) ;;
    *) fail "$binary is not statically linked" ;;
    esac
    case "$info" in
    *"not stripped"*) fail "$binary is not stripped" ;;
    esac
    # ldd cannot inspect a foreign architecture, so it only backs up file(1) when running natively.
    if [ "$run" = "--run" ]; then
        ldd_status=0
        out=$(ldd "$binary" 2>&1) || ldd_status=$?
        echo "$out"
        case "$out" in
        *"not a dynamic executable"* | *"statically linked"*) ;;
        *) fail "ldd reports dynamic dependencies (exit $ldd_status)" ;;
        esac
    fi
    ;;
aarch64-apple-darwin)
    case "$info" in
    *Mach-O*) ;;
    *) fail "$binary is not a Mach-O binary" ;;
    esac
    if [ "$(uname -s)" = Darwin ]; then
        deps=$(otool -L "$binary") || fail "otool -L failed on $binary"
        headers=$(otool -l "$binary") || fail "otool -l failed on $binary"
    else
        # llvm-tools-preview supplies a Mach-O reader on the Linux build host.
        objdump=${LLVM_OBJDUMP:-$(rustc --print target-libdir)/../bin/llvm-objdump}
        deps=$("$objdump" --macho --dylibs-used "$binary") || fail "cannot read Mach-O libraries"
        headers=$("$objdump" --macho --private-headers "$binary") || fail "cannot read Mach-O headers"
    fi
    printf '%s\n' "$headers" | awk '
        $1 == "cmd" { signature = ($2 == "LC_CODE_SIGNATURE") }
        signature && $1 == "datasize" && $2 > 0 { found = 1 }
        END { exit !found }
    ' || fail "no embedded code signature"
    libs=$(printf '%s\n' "$deps" | tail -n +2 | awk '{print $1}')
    echo "$libs"
    [ -n "$libs" ] || fail "no Mach-O libraries listed"
    # Everything the binary links must ship with macOS: /usr/lib (libSystem, libc++) or /System.
    for lib in $libs; do
        case "$lib" in
        /usr/lib/* | /System/*) ;;
        *) fail "links non-system library $lib" ;;
        esac
    done
    ;;
esac

[ "$run" = "--run" ] || exit 0

"$binary" --version

runs=${STARTUP_RUNS:-200}
max_ms=${STARTUP_MAX_MS:-20}
# macOS date has no %N and hyperfine is not preinstalled, so time the loop with python3 (on both runners).
python3 -I - "$binary" "$runs" "$max_ms" <<'PY'
import subprocess, sys, time

binary, runs, max_ms = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
for _ in range(10):  # warm the page cache
    subprocess.run([binary, "--version"], stdout=subprocess.DEVNULL, check=True)
start = time.perf_counter()
for _ in range(runs):
    subprocess.run([binary, "--version"], stdout=subprocess.DEVNULL, check=True)
mean_ms = (time.perf_counter() - start) * 1000 / runs
print(f"startup: mean {mean_ms:.2f} ms over {runs} runs of --version (limit {max_ms:g} ms)")
sys.exit(0 if mean_ms < max_ms else 1)
PY
