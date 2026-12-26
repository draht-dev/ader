# Releases

[The workflow](https://github.com/draht-dev/ader/blob/main/.github/workflows/release.yml) runs on manual dispatch and
pushes of `v*` tags. **Only a tag push publishes.** The version of the `ader`
package in locked Cargo metadata selects the build path. A tag must match
`v<version>` exactly. Build metadata (`+...`) is rejected.

| Target | Prerelease (version contains `-`) | Stable |
| --- | --- | --- |
| `x86_64-unknown-linux-musl` | Build and run on self-hosted Linux | Same |
| `aarch64-unknown-linux-musl` | Cross-build and inspect on Linux. Run `--version` under `qemu-aarch64` only if already installed | Cross-build on Linux, run the packaged binary on `ubuntu-24.04-arm` |
| `aarch64-apple-darwin` | Cross-build and inspect on Linux, no execution | Build and run on `macos-15` |

**Prereleases** use a single self-hosted x86_64 Linux job. It builds all three
targets with Zig, checks the binaries, packs the archives and verifies their
checksums. A manual run prints the checks and `SHA256SUMS` in the job summary.
On a tag push the job attaches the files directly to a GitHub prerelease and
keeps it out of Latest. Neither path uses hosted runners or Actions artifacts.

**Stable releases** require all three native checks. The build jobs upload
the archives to Actions, then a checksums job combines them into `release-files`.
Manual runs stop there. Download the artifact within three days. A tag run
checks the manifest again before publishing.

Every release includes the three archives, `SHA256SUMS` and `install.sh`. The
notes describe which binaries ran. An archive named
`ader-<version>-<target>.tar.gz` contains a directory with the same name minus
`.tar.gz`. It holds `ader`, `LICENSE`, `README.md` and the full `docs/` directory.
The installer copies only the executable. To read the guides offline, unpack
the archive and open `README.md` beside `docs/`.

A missing target, extra archive or failed check blocks publication.

## Checks and prerequisites

The `plesk-freye` runner needs Rust via rustup, Python 3 with pip, `file`,
`ldd`, GNU tar and checksum tools, and the GitHub CLI for publishing.

CI and releases use the Rust version of the dev shell. It is written in `ci.yml`
(two jobs) and `release.yml` (two jobs). Raise it there together with `flake.lock`,
and fix the new lints in the same change.

- `file` checks each architecture. Linux binaries must be stripped, static
  musl ELF executables. Native Linux checks also inspect `ldd` output.
- The Apple silicon binary requires **macOS 11.0 or later**. Both builds
  set `MACOSX_DEPLOYMENT_TARGET` from [the shared target](https://github.com/draht-dev/ader/blob/main/scripts/macos-target).
  The [Mach-O check](https://github.com/draht-dev/ader/blob/main/scripts/verify-macho.py) rejects a missing or higher
  `minos` in `LC_BUILD_VERSION` and requires an embedded signature. Only
  libraries under `/usr/lib` or `/System` are allowed. Linux checks them with
  `llvm-objdump` from rustup's `llvm-tools-preview`, macOS with `otool`.
- On Linux the verifier also recomputes the SHA-256 hash of each page before
  the signature, including the final partial page. The primary CodeDirectory
  must cover that entire range and every hash must match. This catches changes
  to signed bytes after linking. It cannot verify a launch on macOS, a signing
  identity or notarization.
- Native runs warm up with ten `ader --version` calls, then require a mean
  below 20 ms over 200 runs. Emulated checks skip timing.

The [first](https://github.com/draht-dev/ader/actions/runs/49538561988),
[second](https://github.com/draht-dev/ader/actions/runs/49678802018) and
[third](https://github.com/draht-dev/ader/actions/runs/49679732289) December 2026
rehearsals hit macOS billing limits and the Actions artifact quota, which the
owner must address for stable releases. The second also hit a missing arm64 musl
syscall constant, [fixed before the third](https://github.com/draht-dev/ader/commit/dde7ed0fa981431269ba6b5170f88b2c3e4a3fd3).

## Rehearse and publish a prerelease

1. On a release branch from updated main, set `version = "0.1.0-alpha.1"`
   under `[workspace.package]` in the root `Cargo.toml`. Update the lockfile,
   review the diff and merge both files through normal review with green CI.

   ```sh
   cargo update --workspace
   cargo metadata --locked --format-version 1 > /dev/null
   scripts/test-install.sh
   git diff -- Cargo.toml Cargo.lock
   git add Cargo.toml Cargo.lock
   git commit -m "Set the workspace version to 0.1.0-alpha.1"
   ```

2. Rehearse the merged version. Replace `RUN_ID` with the manual run's ID.

   ```sh
   gh workflow run release.yml --ref main -R draht-dev/ader
   gh run list --workflow release.yml -R draht-dev/ader
   gh run view RUN_ID --json headSha,conclusion -R draht-dev/ader
   gh run view RUN_ID --web -R draht-dev/ader
   ```

   Require success and check that the job summary lists all three binaries
   and their checksums for `0.1.0-alpha.1`. Record the run's `headSha`.

3. Tag exactly the reviewed commit. Replace `VERIFIED_SHA` with that SHA.

   ```sh
   git fetch origin main
   git tag -a v0.1.0-alpha.1 VERIFIED_SHA -m "ader 0.1.0-alpha.1"
   git push origin refs/tags/v0.1.0-alpha.1
   ```

4. Once the tag run succeeds, check the prerelease flag, notes and assets.
   Test the published installer in an empty directory on Linux.

   ```sh
   tag=v0.1.0-alpha.1
   gh release view "$tag" --json isPrerelease,body,assets -R draht-dev/ader
   download=$(mktemp -d)
   gh release download "$tag" -R draht-dev/ader -D "$download"
   (cd "$download" && sha256sum --check SHA256SUMS)
   ADER_RELEASE_BASE_URL="file://$download" ADER_INSTALL_DIR="$download/bin" \
     sh "$download/install.sh" "$tag"
   "$download/bin/ader" --version
   ```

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

[CI](https://github.com/draht-dev/ader/blob/main/.github/workflows/ci.yml) also type-checks the workspace, including tests,
for both arm64 targets from x86_64 Linux. QuickJS and ring include C code, so
these checks use Zig. With Rust installed via rustup and a Python virtual
environment active, the equivalent commands are below.

```sh
rustup target add aarch64-unknown-linux-musl aarch64-apple-darwin
python3 -m pip install cargo-zigbuild==0.25.0 ziglang==0.17.1
cargo-zigbuild check --locked --workspace --all-targets --target aarch64-unknown-linux-musl
cargo-zigbuild check --locked --workspace --all-targets --target aarch64-apple-darwin
```

To rehearse the full prerelease job from a clean checkout whose version
already contains a hyphen, continue on x86_64 Linux with Bash. The summary
and archives stay in `dist/`.

```bash
set -eo pipefail
rustup target add x86_64-unknown-linux-musl
rustup component add llvm-tools-preview
mkdir -p dist
cargo metadata --locked --format-version 1 | GITHUB_REF_TYPE=branch GITHUB_REF_NAME=main \
  python3 scripts/release-plan.py > dist/plan
grep -qx 'prerelease=true' dist/plan
VERSION=$(sed -n 's/^version=//p' dist/plan)
TARGETS=$(sed -n 's/^targets=//p' dist/plan | python3 -c 'import json,sys; print(" ".join(json.load(sys.stdin)))')
export VERSION TARGETS GITHUB_STEP_SUMMARY="$PWD/dist/summary.md"
scripts/prerelease.sh
ADER_RELEASE_BASE_URL="file://$PWD/dist" ADER_INSTALL_DIR="$PWD/dist/bin" sh install.sh "v$VERSION"
dist/bin/ader --version
```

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
  [local installation steps](../README.md#install) and the
  [GitHub CLI download example](#rehearse-and-publish-a-prerelease) for authenticated access.
