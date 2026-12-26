#!/usr/bin/env bash
# Build the complete prerelease on one x86_64 Linux runner. Only the workflow publishes.
set -euo pipefail

read -ra targets <<< "${TARGETS:?}"
args=()
for target in "${targets[@]}"; do
    args+=(--target "$target")
done
MACOSX_DEPLOYMENT_TARGET=$(cat scripts/macos-target)
export MACOSX_DEPLOYMENT_TARGET
cargo zigbuild --release --locked --package ader "${args[@]}"

mkdir -p dist
echo '### Binary checks' > dist/notes.md
for target in "${targets[@]}"; do
    bin="target/$target/release/ader"
    case "$target" in
        x86_64-unknown-linux-musl)
            scripts/verify-binary.sh "$target" "$bin" --run
            result='ran natively on Linux, including the startup check'
            ;;
        aarch64-unknown-linux-musl)
            scripts/verify-binary.sh "$target" "$bin"
            result='built and inspected on Linux, not run'
            if command -v qemu-aarch64 >/dev/null; then
                version=$(qemu-aarch64 "$bin" --version)
                [[ "$version" == "ader ${VERSION:?}" ]] || { echo "unexpected version: $version" >&2; exit 1; }
                result='ran --version under qemu-aarch64 on Linux'
            fi
            ;;
        aarch64-apple-darwin)
            scripts/verify-binary.sh "$target" "$bin"
            result="built on Linux for macOS $MACOSX_DEPLOYMENT_TARGET or later, checked system libraries and signed page hashes, not run"
            ;;
        *) echo "unrecognized target: $target" >&2; exit 1 ;;
    esac
    scripts/package.sh "$target" "$VERSION" "$bin"
    printf -- '- **%s** — %s.\n' "$target" "$result" >> dist/notes.md
done

(cd dist && ../scripts/checksums.sh)
{
    cat dist/notes.md
    echo
    echo '### SHA256SUMS'
    echo '```'
    cat dist/SHA256SUMS
    echo '```'
} >> "$GITHUB_STEP_SUMMARY"
