//! A Rust field or return type is a name in the crate that wrote it. When two
//! crates of a workspace each declare an `Engine`, a receiver typed through a
//! struct another file declares is still the one `Engine` of the crate both
//! files are in, and never the other crate's.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::Resolver;

fn calls(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut calls: Vec<_> = resolver
        .resolve_all(&extractions)
        .unwrap()
        .edges
        .iter()
        .filter(|edge| edge.edge_kind == EdgeKind::Calls)
        .map(|edge| (edge.source_symbol.clone(), edge.target_symbol.clone()))
        .collect();
    calls.sort();
    calls
}

fn targets(calls: &[(String, String)], from: &str) -> Vec<String> {
    calls
        .iter()
        .filter(|(source, _)| source == from)
        .map(|(_, target)| target.clone())
        .collect()
}

const ALPHA_LIB: (&str, &str) = (
    "crates/alpha/src/lib.rs",
    "pub mod engine;\npub mod state;\npub mod drive;\npub mod decoy;\n",
);
const ALPHA_STATE: (&str, &str) = (
    "crates/alpha/src/state.rs",
    "\
mod ops;
use crate::engine::Engine;
use std::sync::Weak;
pub struct State {
    pub engine: Engine,
}
pub struct Store(pub Engine, Weak<Engine>);
",
);
const BETA_LIB: (&str, &str) = (
    "crates/beta/src/lib.rs",
    "pub mod engine;\npub mod state;\n",
);
const BETA_STATE: (&str, &str) = (
    "crates/beta/src/state.rs",
    "\
use crate::engine::Engine;
pub struct State {
    pub engine: Engine,
}
pub struct Store(pub Engine);
",
);

const ALPHA_ENGINE: &str = "\
pub struct Engine;
impl Engine {
    pub fn alpha_tick(&self) {}
}
pub fn make() -> Engine {
    Engine
}
";
const BETA_ENGINE: &str = "\
pub struct Engine;
impl Engine {
    pub fn beta_tick(&self) {}
}
";

/// Another type of alpha declaring every method the tests call, so that no
/// method name is unique in the crate and the unique-name rung cannot answer
/// for the receiver's type.
const DECOY: (&str, &str) = (
    "crates/alpha/src/decoy.rs",
    "\
pub struct Decoy;
impl Decoy {
    pub fn alpha_tick(&self) {}
    pub fn beta_tick(&self) {}
    pub fn other_tick(&self) {}
    pub fn tick(&self) {}
}
",
);

const RUN_OPS: &str = "crates/alpha/src/state/ops.rs::State.run_ops";
const RUN_STORE: &str = "crates/alpha/src/state/ops.rs::Store.run_store";
const RUN_PEER: &str = "crates/alpha/src/state/ops.rs::Store.run_peer";
const DRIVE: &str = "crates/alpha/src/drive.rs::drive";
const DRIVE_CALL: &str = "crates/alpha/src/drive.rs::drive_call";

/// Alpha's callers, each calling `method` on alpha's `Engine`: through a named
/// field, a tuple field, a `Weak` field and a function's value, none of them in a file that
/// declares the struct.
fn workspace(
    alpha_engine: &str,
    beta_engine: &str,
    method: &str,
    decoy: bool,
) -> Vec<(String, String)> {
    let ops = format!(
        "\
use super::*;
impl State {{
    pub fn run_ops(&self) {{
        self.engine.{method}();
    }}
}}
impl Store {{
    pub fn run_store(&self) {{
        self.0.{method}();
    }}
    pub fn run_peer(&self) {{
        self.1.upgrade().unwrap().{method}();
    }}
}}
"
    );
    let drive = format!(
        "\
use crate::state::State;
pub fn drive(state: &State) {{
    state.engine.{method}();
}}
pub fn drive_call() {{
    let engine = crate::engine::make();
    engine.{method}();
}}
"
    );
    let mut files = vec![
        ALPHA_LIB,
        ("crates/alpha/src/engine.rs", alpha_engine),
        ALPHA_STATE,
        ("crates/alpha/src/state/ops.rs", &ops),
        ("crates/alpha/src/drive.rs", &drive),
        BETA_LIB,
        ("crates/beta/src/engine.rs", beta_engine),
        BETA_STATE,
    ];
    if decoy {
        files.push(DECOY);
    }
    calls(&files)
}

#[test]
fn a_field_type_names_its_own_crates_type_when_another_crate_declares_the_name() {
    let calls = workspace(ALPHA_ENGINE, BETA_ENGINE, "alpha_tick", true);
    for caller in [RUN_OPS, RUN_STORE, RUN_PEER, DRIVE, DRIVE_CALL] {
        assert_eq!(
            targets(&calls, caller)
                .iter()
                .filter(|target| !target.ends_with("::make"))
                .collect::<Vec<_>>(),
            ["crates/alpha/src/engine.rs::Engine.alpha_tick"],
            "{caller}: {calls:?}"
        );
    }
}

/// Both crates' `Engine` declare `tick`. With canonical `DeclId`-keyed
/// `scoped_type_methods`, each caller in alpha resolves provably to alpha's
/// `Engine.tick` and never crosses into beta's `Engine.tick`.
#[test]
fn a_method_both_crates_declare_is_not_guessed() {
    let alpha = ALPHA_ENGINE.replace("alpha_tick", "tick");
    let beta = BETA_ENGINE.replace("beta_tick", "tick");
    let calls = workspace(&alpha, &beta, "tick", false);
    for caller in [RUN_OPS, RUN_STORE, RUN_PEER, DRIVE, DRIVE_CALL] {
        let ticks: Vec<_> = targets(&calls, caller)
            .into_iter()
            .filter(|target| target.ends_with(".tick"))
            .collect();
        assert!(
            ticks
                .iter()
                .all(|target| !target.starts_with("crates/beta/")),
            "{caller} must never bind beta's Engine.tick: {ticks:?}"
        );
        assert!(
            ticks.is_empty()
                || ticks == vec!["crates/alpha/src/engine.rs::Engine.tick".to_string()],
            "{caller} must bind only alpha's Engine.tick or abstain: {ticks:?}"
        );
    }
}

/// Only beta's `Engine` declares the method the call names (alpha's comes from
/// something the index does not see, such as a macro). It is the sole entry
/// under `Engine`, and still not alpha's.
#[test]
fn a_method_only_the_other_crates_type_declares_is_not_this_ones() {
    let trait_default = "\
pub trait Tick {
    fn beta_tick(&self) {}
}
pub struct Engine;
impl Tick for Engine {}
";
    for beta in [BETA_ENGINE, trait_default] {
        for decoy in [false, true] {
            let calls = workspace(ALPHA_ENGINE, beta, "beta_tick", decoy);
            assert!(
                !calls.iter().any(|(source, target)| {
                    source.starts_with("crates/alpha/") && target.starts_with("crates/beta/")
                }),
                "decoy {decoy}, beta {beta}: {calls:?}"
            );
        }
    }
}

/// The function's own file returns another `Engine` than the one its crate
/// declares once: one it imports from beta, one it spells by path, or one of
/// two alpha declares.
#[test]
fn a_return_type_that_is_not_the_crates_one_type_is_not_guessed() {
    let caller = (
        "crates/alpha/src/drive.rs",
        "\
pub fn drive_call() {
    let engine = crate::factory::make();
    engine.alpha_tick();
}
",
    );
    let other = "pub struct Engine;\nimpl Engine {\n    pub fn other_tick(&self) {}\n}\n";
    for (factory, extra) in [
        (
            "use crate::engine::Engine;\npub fn make() -> Engine {\n    todo!()\n}\n",
            None,
        ),
        (
            "use beta::engine::Engine;\npub fn make() -> Engine {\n    todo!()\n}\n",
            None,
        ),
        (
            "use crate::engine::Engine;\npub fn make() -> beta::engine::Engine {\n    todo!()\n}\npub fn keep(_: &Engine) {}\n",
            None,
        ),
        (
            "use crate::engine::Engine;\npub fn make() -> Engine {\n    todo!()\n}\n",
            Some(("crates/alpha/src/other.rs", other)),
        ),
    ] {
        let is_alphas = !factory.contains("beta") && extra.is_none();
        let mut files = vec![
            (
                "crates/alpha/src/lib.rs",
                "pub mod engine;\npub mod factory;\npub mod drive;\npub mod decoy;\npub mod other;\n",
            ),
            ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
            ("crates/alpha/src/factory.rs", factory),
            caller,
            DECOY,
            BETA_LIB,
            ("crates/beta/src/engine.rs", BETA_ENGINE),
        ];
        files.extend(extra);
        let calls = calls(&files);
        let ticks = targets(&calls, DRIVE_CALL)
            .into_iter()
            .filter(|target| target.ends_with(".alpha_tick"))
            .count();
        assert_eq!(ticks, usize::from(is_alphas), "{factory}: {calls:?}");
    }
}

/// The same for a field, reached through its `Weak`, when the struct's file
/// imports beta's `Engine`.
#[test]
fn a_field_typed_by_another_crates_type_is_not_this_crates() {
    for (state, is_alphas) in [
        (
            "mod ops;\nuse std::sync::Weak;\nuse crate::engine::Engine;\npub struct Store(pub std::sync::Weak<Engine>);\n",
            true,
        ),
        (
            "mod ops;\nuse std::sync::Weak;\nuse beta::engine::Engine;\npub struct Store(pub Weak<Engine>);\n",
            false,
        ),
    ] {
        let calls = calls(&[
            ALPHA_LIB,
            ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
            ("crates/alpha/src/state.rs", state),
            (
                "crates/alpha/src/state/ops.rs",
                "\
use super::Store;
impl Store {
    pub fn run_peer(&self) {
        self.0.upgrade().unwrap().alpha_tick();
    }
}
",
            ),
            DECOY,
            BETA_LIB,
            ("crates/beta/src/engine.rs", BETA_ENGINE),
        ]);
        assert_eq!(
            targets(&calls, RUN_PEER).len(),
            usize::from(is_alphas),
            "{state}: {calls:?}"
        );
    }
}

/// A receiver whose type the caller spells with the other crate's path keeps
/// its edge although the caller's crate declares the name too.
#[test]
fn a_receiver_spelled_with_the_other_crates_path_keeps_its_edge() {
    let calls = calls(&[
        (
            "crates/alpha/src/lib.rs",
            "\
pub mod engine;
pub struct Holder {
    remote: beta::engine::Engine,
}
impl Holder {
    pub fn run(&self) {
        self.remote.beta_tick();
    }
}
pub fn direct(remote: &beta::engine::Engine) {
    remote.beta_tick();
}
mod inner {
    use beta::engine::Engine;
    pub fn scoped(remote: &Engine) {
        remote.beta_tick();
    }
}
",
        ),
        ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
        BETA_LIB,
        ("crates/beta/src/engine.rs", BETA_ENGINE),
        BETA_STATE,
        DECOY,
    ]);
    for caller in [
        "crates/alpha/src/lib.rs::Holder.run",
        "crates/alpha/src/lib.rs::direct",
        "crates/alpha/src/lib.rs::scoped",
    ] {
        assert_eq!(
            targets(&calls, caller),
            ["crates/beta/src/engine.rs::Engine.beta_tick"],
            "{caller}: {calls:?}"
        );
    }
}

/// The same through an import inside a module, in a file that spells no path.
#[test]
fn a_receiver_of_an_imported_namesake_in_a_module_keeps_its_edge() {
    let calls = calls(&[
        (
            "crates/alpha/src/lib.rs",
            "\
pub mod engine;
pub mod decoy;
use crate::engine::Engine;
pub fn keep(_: &Engine) {}
mod inner {
    use beta::engine::Engine;
    pub fn scoped(remote: &Engine) {
        remote.beta_tick();
    }
}
",
        ),
        ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
        DECOY,
        BETA_LIB,
        ("crates/beta/src/engine.rs", BETA_ENGINE),
        BETA_STATE,
    ]);
    assert_eq!(
        targets(&calls, "crates/alpha/src/lib.rs::scoped"),
        ["crates/beta/src/engine.rs::Engine.beta_tick"],
        "{calls:?}"
    );
}

/// A value the other crate's function makes is that crate's type, spelled
/// nowhere in the calling file.
#[test]
fn a_value_the_other_crate_makes_keeps_its_edge() {
    let beta = format!("{BETA_ENGINE}pub fn build() -> Engine {{\n    Engine\n}}\n");
    let calls = calls(&[
        (
            "crates/alpha/src/lib.rs",
            "\
pub mod engine;
pub mod decoy;
use crate::engine::Engine;
pub fn keep(_: &Engine) {}
pub fn made() {
    beta::engine::build().beta_tick();
}
pub fn constructed() {
    let remote = beta::engine::Engine::new();
    remote.beta_tick();
}
",
        ),
        ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
        DECOY,
        BETA_LIB,
        ("crates/beta/src/engine.rs", &beta),
        BETA_STATE,
    ]);
    for caller in [
        "crates/alpha/src/lib.rs::made",
        "crates/alpha/src/lib.rs::constructed",
    ] {
        assert!(
            targets(&calls, caller)
                .contains(&"crates/beta/src/engine.rs::Engine.beta_tick".to_string()),
            "{caller}: {calls:?}"
        );
    }
}

/// A field, or an accessor's return, typed by beta's `Engine` in the file that
/// declares the struct: imported there, or spelled by path there. A caller in
/// another file of alpha neither imports beta's `Engine` nor spells it, and the
/// name is still beta's, because the file that wrote it says so. Alpha's own
/// `Engine` does not make the method only beta's declares unanswerable.
#[test]
fn a_field_the_owner_file_types_by_the_other_crates_type_keeps_its_edges() {
    let user = (
        "crates/alpha/src/user.rs",
        "\
use crate::holder::Holder;
pub fn by_field(h: &Holder) {
    h.engine.beta_tick();
}
pub fn by_accessor(h: &Holder) {
    h.engine().beta_tick();
}
pub fn by_method(h: &Holder) {
    h.motor().beta_tick();
}
",
    );
    for holder in [
        "\
use beta::engine::Engine;
pub struct Holder {
    pub engine: Engine,
}
impl Holder {
    pub fn engine(&self) -> &Engine {
        &self.engine
    }
    pub fn motor(&self) -> &Engine {
        &self.engine
    }
}
",
        "\
pub struct Holder {
    pub engine: beta::engine::Engine,
}
impl Holder {
    pub fn engine(&self) -> &beta::engine::Engine {
        &self.engine
    }
    pub fn motor(&self) -> &beta::engine::Engine {
        &self.engine
    }
}
",
    ] {
        for decoy in [false, true] {
            let mut files = vec![
                (
                    "crates/alpha/src/lib.rs",
                    "pub mod engine;\npub mod holder;\npub mod user;\npub mod decoy;\n",
                ),
                ("crates/alpha/src/engine.rs", ALPHA_ENGINE),
                ("crates/alpha/src/holder.rs", holder),
                user,
                BETA_LIB,
                ("crates/beta/src/engine.rs", BETA_ENGINE),
            ];
            if decoy {
                files.push(DECOY);
            }
            let calls = calls(&files);
            for from in ["by_field", "by_accessor", "by_method"] {
                let ticks: Vec<String> =
                    targets(&calls, &format!("crates/alpha/src/user.rs::{from}"))
                        .into_iter()
                        .filter(|target| target.ends_with("_tick"))
                        .collect();
                assert_eq!(
                    ticks,
                    ["crates/beta/src/engine.rs::Engine.beta_tick"],
                    "{from}, decoy {decoy}, holder {holder}: {calls:?}"
                );
            }
        }
    }
}
