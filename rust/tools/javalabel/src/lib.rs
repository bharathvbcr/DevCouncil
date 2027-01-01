//! javalabel: the Java counterpart of `tools/accuracy/cmd/golabel`,
//! `rust/tools/rustlabel`, `rust/tools/tslabel`, and `rust/tools/clabel`.
//!
//! It compiles and runs a self-contained JDK `jdk.compiler` (`JavacTask` +
//! `Trees`) shim over every `.java` file DevMap indexes in a checkout,
//! resolves every method call, constructor call, and method reference
//! semantically, maps declaration positions to DevMap symbol IDs through
//! `rustlabel::namer::Namer`, and writes the Java half of
//! `<checkout>/.devmap-accuracy/labels.json`.

pub mod cli;
pub mod run;
pub mod shim;
