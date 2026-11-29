//! tslabel: the TypeScript counterpart of `tools/accuracy/cmd/golabel` and
//! `rust/tools/rustlabel`.
//!
//! It asks the TypeScript compiler's checker what every call, `new`, JSX tag
//! and function reference in a checkout binds to, and writes the TypeScript
//! half of the labels file the corpus runner
//! (`devmap-analyze/tests/real_corpus_accuracy.rs`) scores DevMap against.
//!
//! The work is split where the platform forces it. The checker only exists as
//! JavaScript (`typescript@6.0.3`; the Go port's API is published as
//! `unstable/*` only), so a node shim (`shim/tslabel-shim.mjs`) binds each site
//! to declaration positions. Everything else is here, in Rust: which files are
//! read (DevMap's own discovery), what every position is called (DevMap's own
//! extractor, through rustlabel's [`rustlabel::namer::Namer`]), which bucket a
//! site lands in, coverage, the report and the exit codes.
//!
//! What an answer is worth is the same as for rustlabel: a site the checker
//! cannot answer is unknown and never a label, and its caller is left out of
//! the oracle's `covered_callers`, so DevMap's edges from it are unjudged
//! rather than judged wrong. See [`run`] for the buckets and
//! `rust/testdata/accuracy/README.md` ("TypeScript labels") for the limits.

pub mod cli;
pub mod run;
pub mod shim;
