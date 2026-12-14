//! Embed a build identifier: git hash, dirty flag, and UTC time.
//!
//! `--version` and `doctor --json` must name the binary that is running, not
//! just the crate version string. Two installs with the same version and
//! different git hashes is the skew doctor used to miss.

use std::path::Path;

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let repo = Path::new(&manifest).join("../..");
    dc_build_info::emit_cargo_env(&repo, "DEVMAP");
}
