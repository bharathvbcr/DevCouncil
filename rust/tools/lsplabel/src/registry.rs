//! Pinned language server registry derived from `LANGUAGE_SPECS`.
//!
//! Every entry maps a `LANGUAGE_SPECS` grammar/language and its `lsp_id` to
//! the exact server binary, CLI arguments, and pinned version used in the
//! containerized oracle runner (`tools/accuracy/oracle/Dockerfile`).

use devmap_extract::languages::{LanguageSpec, LANGUAGE_SPECS};
use devmap_resolve::lsp::LspServerSpec;
use serde::Serialize;

/// Pinned invocation metadata for one oracle-covered language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OracleServerSpec {
    /// DevMap language key (matches `detect_language` / `corpora.json`).
    pub language: &'static str,
    /// `lsp_id` declared in `devmap_extract::languages::LANGUAGE_SPECS`.
    pub lsp_id: &'static str,
    /// Executable name on `PATH` inside the pinned oracle container.
    pub binary: &'static str,
    /// CLI arguments to launch the server in stdio JSON-RPC mode.
    pub args: &'static [&'static str],
    /// Exact pinned version installed in `tools/accuracy/oracle/Dockerfile`.
    pub pinned_version: &'static str,
    /// File extensions owned by this language.
    pub extensions: &'static [&'static str],
}

impl OracleServerSpec {
    pub fn as_lsp_server_spec(&self) -> LspServerSpec {
        LspServerSpec {
            binary: self.binary,
            args: self.args,
            extensions: self.extensions,
        }
    }

    /// Look up the corresponding `LanguageSpec` in `LANGUAGE_SPECS`.
    pub fn language_spec(&self) -> Option<&'static LanguageSpec> {
        LANGUAGE_SPECS.iter().find(|s| {
            s.lsp_id == self.lsp_id && s.extensions.iter().any(|e| self.extensions.contains(e))
        })
    }
}

/// All 18 languages supported by the containerized LSP oracle pipeline.
///
/// Every entry's `lsp_id` and extensions are verified against `LANGUAGE_SPECS`
/// by unit tests so this table cannot drift from the extractor registry.
pub const ORACLE_SERVERS: &[OracleServerSpec] = &[
    OracleServerSpec {
        language: "typescript",
        lsp_id: "typescript",
        binary: "typescript-language-server",
        args: &["--stdio"],
        pinned_version: "4.3.4",
        extensions: &[".ts", ".mts", ".cts"],
    },
    OracleServerSpec {
        language: "tsx",
        lsp_id: "typescript",
        binary: "typescript-language-server",
        args: &["--stdio"],
        pinned_version: "4.3.4",
        extensions: &[".tsx"],
    },
    OracleServerSpec {
        language: "javascript",
        lsp_id: "javascript",
        binary: "typescript-language-server",
        args: &["--stdio"],
        pinned_version: "4.3.4",
        extensions: &[".js", ".jsx", ".mjs", ".cjs"],
    },
    OracleServerSpec {
        language: "python",
        lsp_id: "python",
        binary: "pyright-langserver",
        args: &["--stdio"],
        pinned_version: "1.1.398",
        extensions: &[".py", ".pyi"],
    },
    OracleServerSpec {
        language: "go",
        lsp_id: "gopls",
        binary: "gopls",
        args: &["serve"],
        pinned_version: "0.18.1",
        extensions: &[".go"],
    },
    OracleServerSpec {
        language: "rust",
        lsp_id: "rust-analyzer",
        binary: "rust-analyzer",
        args: &[],
        pinned_version: "1.100.0",
        extensions: &[".rs"],
    },
    OracleServerSpec {
        language: "java",
        lsp_id: "jdtls",
        binary: "jdtls",
        args: &[],
        pinned_version: "1.46.0",
        extensions: &[".java"],
    },
    OracleServerSpec {
        language: "csharp",
        lsp_id: "omnisharp",
        binary: "OmniSharp",
        args: &["-lsp"],
        pinned_version: "1.39.13",
        extensions: &[".cs"],
    },
    OracleServerSpec {
        language: "php",
        lsp_id: "intelephense",
        binary: "intelephense",
        args: &["--stdio"],
        pinned_version: "1.14.4",
        extensions: &[".php", ".phtml"],
    },
    OracleServerSpec {
        language: "ruby",
        lsp_id: "solargraph",
        binary: "solargraph",
        args: &["stdio"],
        pinned_version: "0.51.1",
        extensions: &[".rb", ".rake"],
    },
    OracleServerSpec {
        language: "c",
        lsp_id: "clangd",
        binary: "clangd",
        args: &["--background-index=false"],
        pinned_version: "19.1.7",
        extensions: &[".c", ".h"],
    },
    OracleServerSpec {
        language: "cpp",
        lsp_id: "clangd",
        binary: "clangd",
        args: &["--background-index=false"],
        pinned_version: "19.1.7",
        extensions: &[".cc", ".cpp", ".cxx", ".C", ".hh", ".hpp", ".hxx"],
    },
    OracleServerSpec {
        language: "swift",
        lsp_id: "sourcekit-lsp",
        binary: "sourcekit-lsp",
        args: &[],
        pinned_version: "6.0.3",
        extensions: &[".swift"],
    },
    OracleServerSpec {
        language: "kotlin",
        lsp_id: "kotlin-language-server",
        binary: "kotlin-language-server",
        args: &[],
        pinned_version: "1.3.13",
        extensions: &[".kt", ".kts"],
    },
    OracleServerSpec {
        language: "scala",
        lsp_id: "metals",
        binary: "metals",
        args: &[],
        pinned_version: "1.5.2",
        extensions: &[".scala", ".sc"],
    },
    OracleServerSpec {
        language: "dart",
        lsp_id: "dart-analysis-server",
        binary: "dart",
        args: &["language-server", "--protocol=lsp"],
        pinned_version: "3.7.2",
        extensions: &[".dart"],
    },
    OracleServerSpec {
        language: "lua",
        lsp_id: "lua-language-server",
        binary: "lua-language-server",
        args: &[],
        pinned_version: "3.13.9",
        extensions: &[".lua"],
    },
    OracleServerSpec {
        language: "nix",
        lsp_id: "nil",
        binary: "nil",
        args: &[],
        pinned_version: "2025-03-01",
        extensions: &[".nix"],
    },
];

/// Look up an oracle server spec by DevMap language name (e.g. `"java"`, `"python"`, `"c"`).
pub fn find_oracle_server(language: &str) -> Option<&'static OracleServerSpec> {
    ORACLE_SERVERS
        .iter()
        .find(|spec| spec.language.eq_ignore_ascii_case(language))
}
