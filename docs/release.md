# Releases

## Targets

| Target | Linking |
| --- | --- |
| `x86_64-unknown-linux-musl` | fully static |
| `aarch64-unknown-linux-musl` | fully static |
| `aarch64-apple-darwin` | dynamic, system libraries only |

macOS cannot link fully static binaries. The macOS build is a normal binary that links only
what ships with the OS (`/usr/lib`, `/System`); the release workflow fails if `otool -L`
shows anything else. Intel Macs are not built.

## Cutting a release

1. Set `workspace.package.version` in `Cargo.toml`, run `cargo update -w` (or any build) so
   `Cargo.lock` follows, and merge both files.
2. Push a tag `v<version>`. The workflow fails if the tag differs from the crate version, if
   `Cargo.lock` is out of sync (`cargo metadata --locked`), or if the version has `+build`
   metadata (release file names do not allow it). Only a tag push publishes; running the
   workflow manually, even on a tag, only uploads artifacts.

[`.github/workflows/release.yml`](../.github/workflows/release.yml) then builds the three
targets, checks them, and publishes `ader-<version>-<target>.tar.gz`, `SHA256SUMS` and
`install.sh` to a GitHub Release (a tag with a `-` suffix becomes a prerelease). A manual
`workflow_dispatch` run builds and uploads artifacts only.

Each tarball holds `ader-<version>-<target>/` with `ader`, `LICENSE` and `README.md`.

## Checks in the workflow

- Linux: `file` must report static linking and a stripped binary; on x86_64 also `ldd`.
- macOS: `otool -L` lists only `/usr/lib` and `/System` libraries.
- Every target: `file` must report the expected architecture; a wrong-architecture or
  uninspectable binary fails.
- Native runs (x86_64 Linux, arm64 macOS, and the arm64 Linux binary on a `ubuntu-24.04-arm`
  runner in the `verify-arm64` job): `ader --version` runs 200 times; the mean must stay under
  20 ms (`scripts/verify-binary.sh`).

## Why cargo-zigbuild

Both Linux targets are cross-built on `ubuntu-latest` with `cargo-zigbuild`. The dependency tree
contains C code (QuickJS, ring), so a plain Rust musl target is not enough: a C cross
compiler is needed. `zig cc` provides one for both architectures from a pip install. The
alternative, building on native `ubuntu-24.04-arm` runners, would need a musl C toolchain on
each runner; instead the arm64 binary is cross-built like the x86_64 one and then run and
measured natively on an arm64 runner. `cross` needs Docker images per target and is slower.

## Local builds

```sh
nix build .#ader-static                      # static musl binary for this machine's Linux arch
scripts/package.sh x86_64-unknown-linux-musl 0.0.1 result/bin/ader
scripts/test-install.sh                      # installer test against a fake release
```

## Installer

`install.sh [VERSION]` picks the tarball for `uname -s`/`uname -m`, downloads it and
`SHA256SUMS`, checks the checksum, and copies `ader` to `${ADER_INSTALL_DIR:-$HOME/.local/bin}`.
`ADER_RELEASE_BASE_URL` points it at another directory; only `https://` (including redirects)
and `file://` are accepted. Names in `SHA256SUMS` must match `ader-<semver>-<target>.tar.gz`
with a 64-digit lowercase hex checksum, exactly one per target. The new binary is run with
`--version` before it replaces an installed one. While the repository is private, download
the release with `gh release download` and install from the local directory (see the README).
Curl is required.
