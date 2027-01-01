//! clabel: the C counterpart of `tools/accuracy/cmd/golabel`,
//! `rust/tools/rustlabel`, and `rust/tools/tslabel`.
//!
//! It reads `compile_commands.json` (when present) or discovers include paths
//! under a C checkout, invokes `clang -Xclang -ast-dump=json -fsyntax-only`
//! on each translation unit, and writes the C half of the labels file
//! (`devmap-analyze/tests/real_corpus_accuracy.rs` reads it as
//! `<checkout>/.devmap-accuracy/labels.json`).
//!
//! It is a measuring instrument and ships in no released binary: a workspace
//! member with `publish = false` and `dist = false`.

pub mod clang;
pub mod cli;
pub mod run;
