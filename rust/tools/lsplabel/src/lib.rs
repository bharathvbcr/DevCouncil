//! Multi-language LSP ground-truth oracle for DevMap accuracy verification.
//!
//! Queries language servers registered in `devmap_extract::languages::LANGUAGE_SPECS`
//! (`lsp_id`) to generate reproducible `recall`, `oracle`, and `dead` labels in the
//! exact JSON schema consumed by `devmap-analyze/tests/real_corpus_accuracy.rs`.

pub mod cli;
pub mod registry;
pub mod run;
pub mod server;
