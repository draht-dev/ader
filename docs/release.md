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

1. Set `workspace.package.version` in `Cargo.toml` and merge it.
2. Push a tag `v<version>`. The workflow refuses a tag that differs from the crate version.

[`.github/workflows/release.yml`](../.github/workflows/release.yml) then builds the three
targets, checks them, and publishes `ader-<version>-<target>.tar.gz`, `SHA256SUMS` and
`install.sh` to a GitHub Release (a tag with a `-` suffix becomes a prerelease). A manual
`workflow_dispatch` run builds and uploads artifacts only.

Each tarball holds `ader-<version>-<target>/` with `ader`, `LICENSE` and `README.md`.

## Checks in the workflow

- Linux: `file` must report static linking and a stripped binary; on x86_64 also `ldd`.
- macOS: `otool -L` lists only `/usr/lib` and `/System` libraries.
- Native targets (x86_64 Linux, arm64 macOS): `ader --version` runs 200 times; the mean must
  stay under 20 ms (`scripts/verify-binary.sh`). The arm64 Linux binary is only checked
  statically, because the runner cannot execute it.

## Why cargo-zigbuild

Both Linux targets are cross-built on `ubuntu-latest` with `cargo-zigbuild`. The dependency tree
contains C code (QuickJS, ring), so a plain Rust musl target is not enough: a C cross
compiler is needed. `zig cc` provides one for both architectures from a pip install. The
alternative, native `ubuntu-24.04-arm` runners, is not available for private repositories.
`cross` needs Docker images per target and is slower.

## Local builds

```sh
nix build .#ader-static                      # static musl binary for this machine's Linux arch
scripts/package.sh x86_64-unknown-linux-musl 0.0.1 result/bin/ader
scripts/test-install.sh                      # installer test against a fake release
```

## Installer

`install.sh [VERSION]` picks the tarball for `uname -s`/`uname -m`, downloads it and
`SHA256SUMS`, checks the checksum, and copies `ader` to `${ADER_INSTALL_DIR:-$HOME/.local/bin}`.
`ADER_RELEASE_BASE_URL` points it at another directory (for mirrors and tests). The release
is currently in a private repository, so the download URLs need public access or a mirror.
