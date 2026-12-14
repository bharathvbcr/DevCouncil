//! Embed a build identifier shared by every helper binary that emits `--version`
//! through `dc_proc::cli::version_object` (`dcstore`, `dcverify`, `dcgrep`,
//! `dcredact`, `dcjsoncheck`, `dc-parity`).

use std::path::Path;

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let repo = Path::new(&manifest).join("../..");
    dc_build_info::emit_cargo_env(&repo, "DC");
}
