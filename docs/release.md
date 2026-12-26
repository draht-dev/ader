# Releases

[The release workflow](../.github/workflows/release.yml) builds on a manual
dispatch or a push of a `v*` tag. **Only a tag push publishes.** Dispatching
manually on a tag still stops at Actions artifacts.

| Target | Build | Native verification |
| --- | --- | --- |
| `x86_64-unknown-linux-musl` | Static, stripped, Zig on self-hosted x86_64 Linux | Same runner |
| `aarch64-unknown-linux-musl` | Static, stripped, Zig on self-hosted x86_64 Linux | Packaged binary on `ubuntu-24.04-arm` |
| `aarch64-apple-darwin` | Apple silicon, dynamically linked on `macos-15` | Same runner, system libraries only |

Every build checks the architecture with `file`. Linux checks static linkage
and stripping, with `ldd` on native runs. On macOS, `otool -L` must list only
libraries under `/usr/lib` or `/System`. Each native check runs `ader --version`
ten times to warm up, then measures 200 runs. The mean must be under 20 ms.

Each `ader-<version>-<target>.tar.gz` contains a directory of the same name
without the suffix, holding `ader`, `LICENSE` and `README.md`. The checksums job
requires exactly the planned archives, generates and verifies `SHA256SUMS`, and
uploads them together as `release-files`. Actions artifacts expire after three
days. A published GitHub Release also includes `install.sh`.

## Prerequisites and failure diagnosis

The `plesk-freye` Linux runners need Python 3 with pip, `file`, `ldd`, GNU
tar and checksum tools, and the GitHub CLI for publishing. GitHub-hosted arm64
Linux verification is required even for Linux-only releases. Check that the
account can start the required hosted runners and has free Actions artifact
storage before tagging. Short retention reduces future usage. It cannot clear a
full quota immediately.

The December 2026 manual runs separated a compiler error from two account issues.

| Run (UTC) | What happened |
| --- | --- |
| [Dec 15, 12:20](https://github.com/draht-dev/ader/actions/runs/49538561988) | Both Linux packages built and passed their build-runner checks. Both uploads hit the artifact storage quota. |
| [Dec 15, 23:57](https://github.com/draht-dev/ader/actions/runs/49678802018) | x86_64 hit the quota. arm64 musl failed to compile because libc lacked `SYS_kexec_file_load`. Fixed on main in [dde7ed0](https://github.com/draht-dev/ader/commit/dde7ed0fa981431269ba6b5170f88b2c3e4a3fd3). |
| [Dec 16, 00:03](https://github.com/draht-dev/ader/actions/runs/49679732289) | Both Linux targets built and packaged after that fix. Both uploads still hit the quota. |

In **all three runs** GitHub declined to start macOS, citing failed payments or
the spending limit. There is no macOS compiler log for these runs. A separate
[Darwin portability fix](https://github.com/draht-dev/ader/commit/709127b42cfe5b4a1c98290fd5745c80134a34d3)
is already on main. The owner needs to resolve billing or spending limits and
free artifact storage or increase its allowance. None of the runs reached native
arm64 verification or publication.

## Rehearse and publish a prerelease

For `v0.1.0-alpha.1`, start from updated main with the release workflow merged.

1. In a release branch, set `version = "0.1.0-alpha.1"` under `[workspace.package]`
   in the root `Cargo.toml`. Update and check the lockfile, then commit and merge
   both files through normal review. Require green CI.

   ```sh
   cargo update --workspace
   cargo metadata --locked --format-version 1 > /dev/null
   scripts/test-install.sh
   git diff -- Cargo.toml Cargo.lock
   git add Cargo.toml Cargo.lock
   git commit -m "Set the workspace version to 0.1.0-alpha.1"
   ```

2. Decide the target set **before** the rehearsal. The default requires all three.
   If macOS is unavailable and the owner explicitly chooses a Linux-only
   prerelease, set the Actions repository variable for just this tag.

   ```sh
   gh variable set ADER_LINUX_ONLY_TAG --body v0.1.0-alpha.1 -R draht-dev/ader
   ```

   Only an exact match to the crate's `v<version>` selects both Linux targets
   without macOS. The plan emits a warning. Publication forces a prerelease,
   excludes it from Latest and labels the title and notes **Linux only**.
   A failed required job always blocks publication. If the hosted arm64 Linux
   runner or artifact storage is also unavailable, resolve that first.

3. Rehearse the merged version. Record the SHA shown by the successful run.
   Inspect its plan and download the `release-files` artifact. On Linux, replace
   `RUN_ID` with that run's number.

   ```sh
   gh workflow run release.yml --ref main -R draht-dev/ader
   gh run list --workflow release.yml -R draht-dev/ader
   gh run view RUN_ID --json headSha,conclusion -R draht-dev/ader
   rehearsal=$(mktemp -d)
   gh run download RUN_ID -n release-files -D "$rehearsal" -R draht-dev/ader
   (cd "$rehearsal" && sha256sum --check SHA256SUMS)
   ADER_RELEASE_BASE_URL="file://$rehearsal" ADER_INSTALL_DIR="$rehearsal/bin" \
     sh install.sh v0.1.0-alpha.1
   "$rehearsal/bin/ader" --version
   ```

4. Leave the target selection unchanged. Fetch the reviewed commit and tag the
   exact SHA from step 3. Replace `VERIFIED_SHA` with that SHA.

   ```sh
   git fetch origin main
   git tag -a v0.1.0-alpha.1 VERIFIED_SHA -m "ader 0.1.0-alpha.1"
   git push origin refs/tags/v0.1.0-alpha.1
   ```

   The workflow checks the lockfile, requires the tag to match Cargo's version,
   and rejects `+build` metadata. A version containing `-` becomes a prerelease.
   After the tag run succeeds, check the prerelease flag, title and assets.

   ```sh
   gh release view v0.1.0-alpha.1 --json name,isPrerelease,assets -R draht-dev/ader
   ```

   If you set the Linux-only variable, remove it after publication with
   `gh variable delete ADER_LINUX_ONLY_TAG -R draht-dev/ader`. Other tags ignore
   the old value.

## Local verification

For x86_64 Linux with Nix, Python 3, `file` and `ldd` on PATH, run the following.
On arm64 Linux, substitute `aarch64-unknown-linux-musl`.

```sh
nix build .#ader-static
scripts/verify-binary.sh x86_64-unknown-linux-musl result/bin/ader --run
scripts/test-install.sh
```

The installer suite uses local fixtures including the prerelease plan, archive,
checksum and a binary stub that reports `ader 0.1.0-alpha.1`. No tag is needed.

[CI](../.github/workflows/ci.yml) also type-checks the workspace, including tests,
for both arm64 targets from x86_64 Linux. QuickJS and ring include C code, so
these checks use Zig. With Rust installed via rustup and a Python virtual
environment active, the equivalent commands are below.

```sh
rustup target add aarch64-unknown-linux-musl aarch64-apple-darwin
python3 -m pip install cargo-zigbuild==0.25.0 ziglang==0.17.1
cargo-zigbuild check --locked --workspace --all-targets --target aarch64-unknown-linux-musl
cargo-zigbuild check --locked --workspace --all-targets --target aarch64-apple-darwin
```

This catches target-specific compile errors. Linking, system library checks and
execution still require the release jobs.

## Installer

From a trusted checkout, `sh install.sh [VERSION]` chooses the target by OS and
architecture, checks the archive against `SHA256SUMS` and runs the staged binary
with `--version` before an atomic replacement. It needs curl, tar, gzip and
`sha256sum` or `shasum`. Checksums detect corruption. Only use a release source
you trust, since that source also supplies the manifest.

- Use `0.1.0-alpha.1` or `v0.1.0-alpha.1` to pin a prerelease. The positional
  version takes precedence over `ADER_VERSION`. Omitting both selects Latest,
  which requires a published stable release.
- `ADER_INSTALL_DIR` defaults to `$HOME/.local/bin`. No sudo is used.
- `ADER_RELEASE_BASE_URL` overrides the download directory. It must start with
  `https://` (redirects must stay on HTTPS) or `file://`. See the
  [download example](../README.md#install) for authenticated access.
