//! Failing-before-fix regression tests for top-level constant/macro/C-header
//! symbol extraction across all eight benchmarked languages (Rust, Go,
//! TypeScript, Python, Swift, Kotlin, C, and Java).

use devmap_extract::extract_file;
use devmap_extract::model::{LineIndex, SymbolKind};

fn sym<'a>(
    extraction: &'a devmap_extract::model::Extraction,
    name: &str,
) -> Option<&'a devmap_extract::model::ExtractedSymbol> {
    extraction.symbols.iter().find(|s| s.name == name)
}

#[test]
fn top_level_constants_and_macros_across_eight_languages() {
    // 1. Rust: const, static, macro_rules!
    let rs_src = "pub const MAX_ITEMS: usize = 64;\nstatic FLAG: bool = true;\nmacro_rules! mk {\n    () => { 1 };\n}\n";
    let rs = extract_file("src/lib.rs", rs_src);
    let rs_idx = LineIndex::new(rs_src);
    let c = sym(&rs, "MAX_ITEMS").expect("Rust const_item must be extracted");
    assert_eq!(rs_idx.line_range(&c.span), (1, 1));
    assert!(
        sym(&rs, "FLAG").is_some(),
        "Rust static_item must be extracted"
    );
    let m = sym(&rs, "mk").expect("Rust macro_rules! must be extracted");
    assert_eq!(m.kind, SymbolKind::Macro);
    assert_eq!(rs_idx.line_range(&m.span), (3, 5));

    // 2. Go: const, var
    let go_src =
        "package p\n\nconst (\n\tMaxRetries = 3\n\tminRetries = 1\n)\nvar GlobalTimeout = 30\n";
    let go = extract_file("pkg/cfg.go", go_src);
    let go_idx = LineIndex::new(go_src);
    let g1 = sym(&go, "MaxRetries").expect("Go exported const must be extracted");
    assert_eq!(go_idx.line_range(&g1.span), (4, 4));
    assert!(
        sym(&go, "minRetries").is_some(),
        "Go unexported const must be extracted"
    );
    assert!(
        sym(&go, "GlobalTimeout").is_some(),
        "Go package var must be extracted"
    );

    // 3. TypeScript: exported and local const
    let ts_src = "export const VERSION = \"1.0.0\";\nconst INTERNAL_LIMIT = 42;\n";
    let ts = extract_file("src/config.ts", ts_src);
    let ts_idx = LineIndex::new(ts_src);
    let t1 = sym(&ts, "VERSION").expect("TS exported const must be extracted");
    assert_eq!(ts_idx.line_range(&t1.span), (1, 1));
    assert!(
        sym(&ts, "INTERNAL_LIMIT").is_some(),
        "TS local const must be extracted"
    );

    // 4. Python: module-level constants (plain and annotated)
    let py_src = "DEFAULT_TIMEOUT = 10\nMAX_CONCURRENCY: int = 4\n";
    let py = extract_file("app/settings.py", py_src);
    let py_idx = LineIndex::new(py_src);
    let p1 = sym(&py, "DEFAULT_TIMEOUT").expect("Python module assignment must be extracted");
    assert_eq!(py_idx.line_range(&p1.span), (1, 1));
    let p2 = sym(&py, "MAX_CONCURRENCY").expect("Python annotated assignment must be extracted");
    assert_eq!(py_idx.line_range(&p2.span), (2, 2));

    // 5. Swift: top-level let/var constants with full declaration span
    let sw_src = "public let defaultPort = 8080\nprivate let fallbackHost =\n    \"localhost\"\n";
    let sw = extract_file("Sources/Config.swift", sw_src);
    let sw_idx = LineIndex::new(sw_src);
    let s1 = sym(&sw, "defaultPort").expect("Swift top-level let must be extracted");
    assert_eq!(sw_idx.line_range(&s1.span), (1, 1));
    let s2 = sym(&sw, "fallbackHost").expect("Swift private top-level let must be extracted");
    assert_eq!(
        sw_idx.line_range(&s2.span),
        (2, 3),
        "Swift top-level property span must cover multiline initializer"
    );

    // 6. Kotlin: top-level const val and multiline val with full declaration span
    let kt_src = "const val PUBLIC_KEY = \"abc\"\ninternal val MULTILINE_KEY =\n    \"xyz\"\n";
    let kt = extract_file("src/Config.kt", kt_src);
    let kt_idx = LineIndex::new(kt_src);
    let k1 = sym(&kt, "PUBLIC_KEY").expect("Kotlin public top-level const val must be extracted");
    assert_eq!(kt_idx.line_range(&k1.span), (1, 1));
    let k2 = sym(&kt, "MULTILINE_KEY")
        .expect("Kotlin internal multiline top-level val must be extracted");
    assert_eq!(
        kt_idx.line_range(&k2.span),
        (2, 3),
        "Kotlin top-level property span must cover multiline initializer"
    );

    // 7. C: object-like macro (#define), function prototype in .h, file-scope const
    let c_hdr = "#define LZ4_VERSION_MAJOR 1\nint LZ4_compress_default(\n    const char* src,\n    char* dst);\nextern const int LZ4_DEFAULT_LEVEL;\n";
    let c = extract_file("lib/lz4.h", c_hdr);
    let c_idx = LineIndex::new(c_hdr);
    let cm = sym(&c, "LZ4_VERSION_MAJOR").expect("C object-like #define macro must be extracted");
    assert_eq!(cm.kind, SymbolKind::Macro);
    assert_eq!(c_idx.line_range(&cm.span), (1, 1));
    let cp = sym(&c, "LZ4_compress_default").expect("C .h function prototype must be extracted");
    assert_eq!(c_idx.line_range(&cp.span), (2, 4));
    let cg =
        sym(&c, "LZ4_DEFAULT_LEVEL").expect("C file-scope global declaration must be extracted");
    assert_eq!(c_idx.line_range(&cg.span), (5, 5));

    // 8. Java: class static final constant and interface constant
    let java_src = "public class Config {\n    public static final String VERSION =\n        \"2.0\";\n}\ninterface Limits {\n    int MAX_SIZE = 100;\n}\n";
    let java = extract_file("src/Config.java", java_src);
    let java_idx = LineIndex::new(java_src);
    let j1 = sym(&java, "VERSION").expect("Java static final constant must be extracted");
    assert_eq!(java_idx.line_range(&j1.span), (2, 3));
    let j2 = sym(&java, "MAX_SIZE").expect("Java interface constant must be extracted");
    assert_eq!(java_idx.line_range(&j2.span), (6, 6));
}
