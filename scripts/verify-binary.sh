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

case "$target" in
*-linux-musl)
    info=$(file -L "$binary")
    echo "$info"
    case "$info" in
    *"statically linked"* | *"static-pie linked"*) ;;
    *) fail "$binary is not statically linked" ;;
    esac
    case "$info" in
    *"not stripped"*) fail "$binary is not stripped" ;;
    esac
    # ldd on a foreign-architecture binary may refuse to run, so file(1) above is the check
    # that applies to every target; ldd is an extra check where it works.
    if [ "$run" = "--run" ]; then
        out=$(ldd "$binary" 2>&1 || true)
        echo "$out"
        case "$out" in
        *"not a dynamic executable"* | *"statically linked"*) ;;
        *) fail "ldd reports dynamic dependencies" ;;
        esac
    fi
    ;;
aarch64-apple-darwin)
    libs=$(otool -L "$binary" | tail -n +2 | awk '{print $1}')
    echo "$libs"
    # Everything the binary links must ship with macOS: /usr/lib (libSystem, libc++) or /System.
    for lib in $libs; do
        case "$lib" in
        /usr/lib/* | /System/*) ;;
        *) fail "links non-system library $lib" ;;
        esac
    done
    ;;
*) fail "unknown target $target" ;;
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
