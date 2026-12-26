// Local stand-ins for the crates.io packages the Rust accuracy fixture's
// workspace names, so `cargo metadata` succeeds with an empty registry and no
// network. `include!`d like its siblings (path relative to the including file):
//
//     include!("../../testsupport/registry_stubs.rs");
//     let stubs = registry_stubs::install(&fixture_copy);
//
// Without them rust-analyzer reports a *warning*, not an error, and falls back
// to `cargo metadata --no-deps`: a workspace with no dependency between its own
// members. Cross-crate calls are then unanswered, and a call whose meaning
// rests on a sibling crate's macro is answered wrong. Whether that happened
// used to depend on what the machine's cargo registry held.
//
// They are empty, and that is enough: labelling the fixture with these gave
// the same labels and per-site trace as with tokio 1.55.0 and tauri 2.13.1.
mod registry_stubs {
    use std::path::{Path, PathBuf};

    /// Name, version, and the features the fixture's manifests turn on.
    const STUBS: [(&str, &str, &[&str]); 2] = [
        (
            "tokio",
            "1.0.0",
            &["macros", "rt", "rt-multi-thread", "sync", "time"],
        ),
        ("tauri", "2.0.0", &[]),
    ];

    /// Write the stubs beside `checkout`, never inside it, where DevMap would
    /// index them, and patch them in through `checkout/.cargo/config.toml`.
    /// Returns the stub folder, which the caller removes.
    pub(crate) fn install(checkout: &Path) -> PathBuf {
        let mut name = checkout
            .file_name()
            .expect("a checkout folder")
            .to_os_string();
        name.push("-registry");
        let root = checkout.with_file_name(name);
        let _ = std::fs::remove_dir_all(&root);
        let mut config = String::from("[patch.crates-io]\n");
        for (name, version, features) in STUBS {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
            let mut manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n\n[features]\n"
            );
            for feature in features {
                manifest.push_str(&format!("{feature} = []\n"));
            }
            std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
            // A literal string: a Windows path keeps its backslashes.
            config.push_str(&format!("{name} = {{ path = '{}' }}\n", dir.display()));
        }
        std::fs::create_dir_all(checkout.join(".cargo")).unwrap();
        std::fs::write(checkout.join(".cargo/config.toml"), config).unwrap();
        root
    }
}
