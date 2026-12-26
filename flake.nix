{
  description = "ader: minimal coding-agent harness in Rust";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell ({
          # Release planning, installer tests and binary verification use Python and file(1).
          packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer python3 file ]
            # bubblewrap is Linux-only; the sandbox crate reports "unsupported" elsewhere.
            ++ lib.optionals stdenv.hostPlatform.isLinux [ bubblewrap ];
        } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # Compiled into ader (crates/sandbox/build.rs) so that `auto` finds this bubblewrap,
          # which is never searched for on PATH, and picks the staging backend in the dev shell.
          ADER_BWRAP_PATH = "${pkgs.bubblewrap}/bin/bwrap";
        });
      });

      # Reproducible static (musl) build for the host's Linux architecture:
      # `nix build .#ader-static`. Not offered on darwin, which cannot link fully static.
      packages = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (system:
        let static = nixpkgs.legacyPackages.${system}.pkgsStatic; in {
          ader-static = static.rustPlatform.buildRustPackage {
            pname = "ader";
            version = cargoToml.workspace.package.version;
            src = nixpkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "--package" "ader" ];
            doCheck = false;
            stripAllList = [ "bin" ];
            meta.mainProgram = "ader";
          };
        });
    };
}
