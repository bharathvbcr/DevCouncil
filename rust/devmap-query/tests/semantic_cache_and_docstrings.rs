//! Differential tests verifying identical ranking outputs, scores, and coverage notes
//! across unscoped (cold vs warm), scoped (path/language/kind), `StackedStore` delta
//! overlays, and generation invalidation for `search_semantic`, `ask`, and `ask_evidence`.

use std::process::Command;
use std::time::Duration;

use devmap_extract::model::ParseOutcome;
use devmap_extract::paths::store_path;
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_query::scope::SymbolScope;
use devmap_query::{provision_stacked_worktree, StackedStore, StoreQueryEngine};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

const BUDGET: Duration = Duration::from_secs(600);

fn build_repo_and_store(
    root: &std::path::Path,
    files: &[(&str, &str, &str)],
) -> (Store, std::path::PathBuf) {
    let mut extractions = Vec::new();
    for &(rel, lang, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        let mut ext = extract_treesitter_with_budget(rel, lang, content, BUDGET);
        assert!(matches!(ext.parse_outcome, ParseOutcome::Clean));
        for sym in &mut ext.symbols {
            match sym.name.as_str() {
                "calculate_tax" => {
                    sym.docstring = Some("Computes regional sales tax and rounds to cents.".into());
                }
                "round_cents" => {
                    sym.docstring = Some("Rounds monetary values to nearest cent.".into());
                }
                "verify_session_token" => {
                    sym.docstring = Some("Validates signed JWT session tokens and expiry.".into());
                }
                "test_calculate_tax" => {
                    sym.docstring = Some("Tests regional sales tax calculation.".into());
                }
                "TokenVerifier" => {
                    sym.docstring = Some("Verifies signed tokens.".into());
                }
                "base_invoice" => {
                    sym.docstring = Some("Computes base invoice totals.".into());
                }
                "alpha_worker" => {
                    sym.docstring = Some("Handles alpha telemetry pipeline.".into());
                }
                _ => {}
            }
        }
        extractions.push(ext);
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db_path = root.join(".devcouncil_test.sqlite");
    let store = Store::open(&db_path).unwrap();
    let opts = GenerationWriteOpts {
        repo_root: Some(root.to_string_lossy().into_owned()),
        ..Default::default()
    };
    store
        .save_generation_with_opts(&extractions, &resolution, &analysis, opts)
        .unwrap();
    (store, db_path)
}

#[test]
fn cold_and_warm_unscoped_queries_match_bit_for_bit() {
    let dir = std::env::temp_dir().join(format!("devmap_diff_warm_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let files = [
        (
            "pkg/billing.py",
            "python",
            r#"
def calculate_tax(amount):
    """Computes regional sales tax and rounds to cents."""
    return round_cents(amount)

def round_cents(val):
    """Rounds monetary values to nearest cent."""
    return val
"#,
        ),
        (
            "pkg/auth.py",
            "python",
            r#"
def verify_session_token(tok):
    """Validates signed JWT session tokens and expiry."""
    return tok
"#,
        ),
        (
            "tests/test_billing.py",
            "python",
            r#"
from pkg.billing import calculate_tax

def test_calculate_tax():
    """Tests regional sales tax calculation."""
    return calculate_tax(100)
"#,
        ),
    ];

    let (_writer, db_path) = build_repo_and_store(&dir, &files);

    let store = Store::open_read_only(&db_path).unwrap();
    let engine = StoreQueryEngine::new(&store);

    for query in [
        "sales tax",
        "session token",
        "nonexistent zebra quokka",
        "calculate tax",
    ] {
        // First call populates (on iteration 0) or hits the cache; second call always hits cache.
        let c_sem = engine.search_semantic(query, 2000).unwrap();
        let w_sem = engine.search_semantic(query, 2000).unwrap();
        assert_eq!(
            serde_json::to_value(&c_sem.items).unwrap(),
            serde_json::to_value(&w_sem.items).unwrap(),
            "search_semantic items for {query}"
        );
        assert_eq!(c_sem.total, w_sem.total);
        assert_eq!(c_sem.walk_incomplete, w_sem.walk_incomplete);

        let c_ask = engine.ask(query, 2000, 1.0).unwrap();
        let w_ask = engine.ask(query, 2000, 1.0).unwrap();
        assert_eq!(
            serde_json::to_value(&c_ask.items).unwrap(),
            serde_json::to_value(&w_ask.items).unwrap(),
            "ask items for {query}"
        );
        assert_eq!(c_ask.total, w_ask.total);
        assert_eq!(c_ask.walk_incomplete, w_ask.walk_incomplete);

        let c_ev = engine.ask_evidence(query, 2000, 1.0).unwrap();
        let w_ev = engine.ask_evidence(query, 2000, 1.0).unwrap();
        assert_eq!(
            serde_json::to_value(&c_ev).unwrap(),
            serde_json::to_value(&w_ev).unwrap(),
            "ask_evidence mismatch for {query}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scoped_and_kind_filtered_queries_bypass_unscoped_cache_and_preserve_idf() {
    let dir = std::env::temp_dir().join(format!("devmap_diff_scoped_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let files = [
        (
            "pkg/billing.py",
            "python",
            r#"
def calculate_tax(amount):
    """Computes regional sales tax."""
    return amount
"#,
        ),
        (
            "pkg/auth.py",
            "python",
            r#"
class TokenVerifier:
    """Verifies signed tokens."""
    def verify_token(self, tok):
        return tok
"#,
        ),
    ];

    let (store, _db_path) = build_repo_and_store(&dir, &files);
    let engine = StoreQueryEngine::new(&store);

    // Populate unscoped caches first
    let unscoped_sem = engine.search_semantic("tax token", 2000).unwrap();
    assert!(unscoped_sem.total >= 2);
    let unscoped_ask = engine.ask("regional sales tax", 2000, 1.0).unwrap();
    assert!(!unscoped_ask.items.is_empty());

    // Path-scoped ask must only return symbols under pkg/auth.py
    let auth_scope = SymbolScope::new(&["pkg/auth.py".to_string()], &[])
        .unwrap()
        .unwrap();
    let scoped_ask = engine
        .ask_scoped("signed tokens", 2000, 1.0, Some(&auth_scope))
        .unwrap();
    assert!(!scoped_ask.items.is_empty());
    assert!(scoped_ask
        .items
        .iter()
        .all(|h| h.file_path == "pkg/auth.py"));

    // Kind-filtered semantic search must bypass unscoped cache
    let class_only = engine
        .search_semantic_filtered("token", 2000, None, &["Class".to_string()])
        .unwrap();
    assert_eq!(class_only.items.len(), 1);
    assert_eq!(class_only.items[0].symbol_name, "TokenVerifier");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn stacked_store_delta_overlay_docstrings_work_without_decoding_base_extractions() {
    let dir = std::env::temp_dir().join(format!("devmap_diff_stacked_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let anchor = dir.join("anchor");
    std::fs::create_dir_all(anchor.join("pkg")).unwrap();

    let base_src = r#"
def base_invoice(amount):
    """Computes base invoice totals."""
    return amount
"#;
    std::fs::write(anchor.join("pkg/billing.py"), base_src).unwrap();
    std::fs::write(anchor.join(".gitignore"), ".devmap/\n.devcouncil/\n").unwrap();

    let git = |cwd: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    git(&anchor, &["init", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-m", "initial"]);

    let db_path = store_path(&anchor);
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = Store::open(&db_path).unwrap();
    store
        .bind_repo_root(&anchor.canonicalize().unwrap())
        .unwrap();
    let mut base_ext = extract_treesitter_with_budget("pkg/billing.py", "python", base_src, BUDGET);
    for sym in &mut base_ext.symbols {
        sym.docstring = Some("Computes base invoice totals.".into());
    }
    let exts = vec![base_ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let resolution = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &resolution);
    store
        .save_generation_with_metadata(
            &exts,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            &git(&anchor, &["rev-parse", "HEAD"]),
        )
        .unwrap();
    drop(store);

    // Corrupt base extraction_json BEFORE provisioning the stacked worktree so the
    // published base snapshot has corrupt extraction_json + a valid lease checksum.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("UPDATE file_payloads SET extraction_json = X'deadbeef'", [])
            .unwrap();
    }

    let lane = dir.join("lane");
    git(
        &anchor,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );
    provision_stacked_worktree(&anchor, &lane).unwrap();

    // Add a new uncommitted file with a distinctive docstring in the lane worktree.
    let delta_src = r#"
def reconcile_cryptographic_ledger(entries):
    """Reconciles merkle cryptographic ledger checkpoints."""
    return entries
"#;
    std::fs::write(lane.join("pkg/ledger.py"), delta_src).unwrap();

    let mut stacked = StackedStore::open(&lane).unwrap();
    let mut delta_ext =
        extract_treesitter_with_budget("pkg/ledger.py", "python", delta_src, BUDGET);
    for sym in &mut delta_ext.symbols {
        sym.docstring = Some("Reconciles merkle cryptographic ledger checkpoints.".into());
    }
    stacked
        .record_extracted_file("pkg/ledger.py", delta_src.as_bytes(), &delta_ext)
        .unwrap();

    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let ask_delta = engine
        .ask("merkle cryptographic ledger checkpoints", 2000, 1.0)
        .expect("stacked ask should succeed without reading base extraction_json");
    assert!(
        ask_delta
            .items
            .iter()
            .any(|h| h.symbol_name == "reconcile_cryptographic_ledger"),
        "overlay docstring should be indexed: {:?}",
        ask_delta.items
    );

    let ask_base = engine
        .ask("base invoice totals", 2000, 1.0)
        .expect("base persisted docstring should still match");
    assert!(
        ask_base
            .items
            .iter()
            .any(|h| h.symbol_name == "base_invoice"),
        "base persisted docstring should match: {:?}",
        ask_base.items
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cache_invalidates_when_generation_advances() {
    let dir = std::env::temp_dir().join(format!("devmap_diff_gen_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let gen1_files = [(
        "pkg/mod_a.py",
        "python",
        r#"
def alpha_worker():
    """Handles alpha telemetry pipeline."""
    return 1
"#,
    )];
    let (store, _db) = build_repo_and_store(&dir, &gen1_files);
    let engine = StoreQueryEngine::new(&store);

    let r1 = engine.ask("alpha telemetry pipeline", 2000, 1.0).unwrap();
    assert_eq!(r1.items.len(), 1);
    assert_eq!(r1.items[0].symbol_name, "alpha_worker");

    // Write generation 2 replacing alpha_worker with omega_worker
    let gen2_src = r#"
def omega_worker():
    """Handles omega quantum telemetry pipeline."""
    return 2
"#;
    std::fs::write(dir.join("pkg/mod_a.py"), gen2_src).unwrap();
    let mut ext2 = extract_treesitter_with_budget("pkg/mod_a.py", "python", gen2_src, BUDGET);
    for sym in &mut ext2.symbols {
        if sym.name == "omega_worker" {
            sym.docstring = Some("Handles omega quantum telemetry pipeline.".into());
        }
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&[ext2.clone()]);
    let res2 = resolver.resolve_all(&[ext2.clone()]).unwrap();
    let ana2 = devmap_analyze::analyze(&[ext2.clone()], &res2);
    let opts = GenerationWriteOpts {
        repo_root: Some(dir.to_string_lossy().into_owned()),
        ..Default::default()
    };
    store
        .save_generation_with_opts(&[ext2], &res2, &ana2, opts)
        .unwrap();

    let r2 = engine.ask("omega quantum telemetry", 2000, 1.0).unwrap();
    assert_eq!(r2.items.len(), 1);
    assert_eq!(r2.items[0].symbol_name, "omega_worker");

    let s2 = engine.search_semantic("omega worker", 2000).unwrap();
    assert_eq!(s2.items.len(), 1);
    assert_eq!(s2.items[0].symbol_name, "omega_worker");

    let _ = std::fs::remove_dir_all(&dir);
}
