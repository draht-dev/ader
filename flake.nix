{
  description = "ader: minimal coding-agent harness in Rust";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc clippy rustfmt rust-analyzer ]
            # bubblewrap is Linux-only; the sandbox crate reports "unsupported" elsewhere.
            ++ lib.optionals stdenv.hostPlatform.isLinux [ bubblewrap ];
        };
      });
    };
}
