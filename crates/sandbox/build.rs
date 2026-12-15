fn main() {
    // A packager can name the bubblewrap to trust, for example a Nix store path.
    println!("cargo:rerun-if-env-changed=ADER_BWRAP_PATH");
}
