#!/usr/bin/env bash
# Run in the directory containing the archives, after all target checks passed.
set -euo pipefail

read -ra targets <<< "${TARGETS:?}"
archives=(*.tar.gz)
(( ${#archives[@]} == ${#targets[@]} )) || { echo "unexpected archive count" >&2; exit 1; }
for target in "${targets[@]}"; do
    sha256sum "ader-$VERSION-$target.tar.gz"
done > SHA256SUMS
cat SHA256SUMS
sha256sum --check SHA256SUMS
