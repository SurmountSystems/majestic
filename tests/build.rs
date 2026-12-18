//! Expose the workspace root so tests can find `tests/fixtures/`, `docs/`, and the
//! root `Cargo.toml` the same way they did when they were part of the root crate.

use std::path::PathBuf;

fn main() {
    let manifest =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().expect("tests/ has a parent");
    println!("cargo:rustc-env=MAJESTIC_WORKSPACE_DIR={}", root.display());
    println!("cargo:rerun-if-changed=build.rs");
}
