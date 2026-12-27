#!/bin/sh
# GitHub Actions on the Linux runners. Keep the toolchain local to this job.
set -eu
dir="$RUNNER_TEMP/zigbuild"
python3 -m pip install --target "$dir" cargo-zigbuild==0.25.0 ziglang==0.17.1
printf '%s\n' "$dir/bin" "$dir/ziglang" >> "$GITHUB_PATH"
