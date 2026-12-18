use std::collections::BTreeMap;

use devmap_extract::model::{EdgeKind, Extraction, ParseOutcome};
use devmap_resolve::{Resolution, ResolutionLimits, Resolver};

fn extract_all(files: &[(&str, &str)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, src)| {
            let ext = devmap_extract::extract_file(path, src);
            assert!(
                matches!(ext.parse_outcome, ParseOutcome::Clean),
                "parse outcome in {path}: {:?}",
                ext.parse_outcome
            );
            ext
        })
        .collect()
}

fn resolve_files(files: &[(&str, &str)]) -> devmap_resolve::ResolutionResult {
    let extractions = extract_all(files);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .expect("resolve_all should succeed")
}

fn call_targets(result: &devmap_resolve::ResolutionResult, source_file: &str) -> Vec<String> {
    let mut out: Vec<String> = result
        .edges
        .iter()
        .filter(|e| e.source_file == source_file && e.edge_kind == EdgeKind::Calls)
        .map(|e| e.target_symbol.clone())
        .collect();
    out.sort();
    out
}

fn ref_targets(result: &devmap_resolve::ResolutionResult, source_file: &str) -> Vec<String> {
    let mut out: Vec<String> = result
        .edges
        .iter()
        .filter(|e| e.source_file == source_file && e.edge_kind == EdgeKind::References)
        .map(|e| e.target_symbol.clone())
        .collect();
    out.sort();
    out
}

#[test]
fn multi_hop_factory_composition_and_destructured_locals_resolve() {
    let repo_store = r#"
export function createRepoStore() {
  const api = {
    // comment inside object literal must not poison earlier members
    openRepo(path: string) { return path; },
    loadGraph: async (id: string) => id,
  };
  return { ...api };
}
"#;
    let test_file = r#"
import { createRepoStore } from './repoStore';

function makeStore() {
  const store = createRepoStore();
  return { store };
}

function harness() {
  const { store } = makeStore();
  return { store };
}

function get(x: unknown) { return x; }

export function runTests() {
  const { store } = makeStore();
  get(store);
  store.openRepo('/repo');
  store.loadGraph('main');

  const h = harness();
  get(h.store);
  h.store.openRepo('/repo2');

  const { store: s2 } = harness();
  get(s2);
  s2.loadGraph('dev');
}
"#;
    let result = resolve_files(&[
        ("src/repoStore.ts", repo_store),
        ("src/repoStore.test.ts", test_file),
    ]);

    let calls = call_targets(&result, "src/repoStore.test.ts");
    let refs = ref_targets(&result, "src/repoStore.test.ts");

    assert!(
        calls
            .iter()
            .filter(|t| t.as_str() == "src/repoStore.ts::createRepoStore.openRepo")
            .count()
            >= 2,
        "expected store.openRepo and h.store.openRepo to bind, got calls={calls:?}, unresolved={:?}",
        result.unresolved
    );
    assert!(
        calls
            .iter()
            .filter(|t| t.as_str() == "src/repoStore.ts::createRepoStore.loadGraph")
            .count()
            >= 2,
        "expected store.loadGraph and s2.loadGraph to bind, got calls={calls:?}"
    );
    assert!(
        refs.iter()
            .any(|t| t == "src/repoStore.ts::createRepoStore"),
        "expected makeStore().store / harness().store value refs to bind to createRepoStore, got refs={refs:?}"
    );
    let uninferred: Vec<_> = result
        .unresolved
        .iter()
        .filter(|u| {
            u.source_file == "src/repoStore.test.ts"
                && matches!(u.callee_name.as_str(), "openRepo" | "loadGraph" | "store")
        })
        .collect();
    assert!(
        uninferred.is_empty(),
        "expected no unresolved entries for openRepo/loadGraph/store, got {uninferred:?}"
    );
}

#[test]
fn react_context_provider_structural_type_alias_resolves_member_call() {
    let auth_ctx = r#"
import { createContext, useContext } from 'react';

export type Auth = {
  user: string;
  signOut: () => void;
};

const AuthContext = createContext<Auth | null>(null);

export function makeAuth(): Auth {
  return {
    user: 'alice',
    signOut() {},
  };
}

export function AuthProvider({ children }: { children: any }) {
  return <AuthContext.Provider value={makeAuth()}>{children}</AuthContext.Provider>;
}

export function useAuth(): Auth {
  const ctx = useContext(AuthContext);
  if (!ctx) throw new Error('missing');
  return ctx;
}
"#;
    let paper_list = r#"
import { useAuth } from './ctx/AuthContext';

export function PaperList() {
  const auth = useAuth();
  return <button onClick={() => auth.signOut()}>Sign out</button>;
}
"#;
    let result = resolve_files(&[
        ("apps/web/src/ctx/AuthContext.tsx", auth_ctx),
        ("apps/web/src/PaperList.tsx", paper_list),
    ]);
    let calls = call_targets(&result, "apps/web/src/PaperList.tsx");
    assert!(
        calls
            .iter()
            .any(|t| t == "apps/web/src/ctx/AuthContext.tsx::makeAuth.signOut"),
        "expected auth.signOut() to bind to makeAuth.signOut, got calls={calls:?}"
    );
}

#[test]
fn sound_abstention_on_mutated_local_conditional_return_and_ambiguous_alias() {
    let factories = r#"
export type DualAuth = {
  signOut: () => void;
};

export function makeAuthA(): DualAuth {
  return {
    signOut() {},
  };
}

export function makeAuthB(): DualAuth {
  return {
    signOut() {},
  };
}

export function makeMutated() {
  const store = {
    openRepo() {},
  };
  store.openRepo = () => {};
  return { store };
}

export function makeConditional(flag: boolean) {
  if (flag) {
    return { run() {} };
  }
  return { run() {} };
}
"#;
    let consumer = r#"
import { DualAuth, makeMutated, makeConditional } from './factories';

export function check(auth: DualAuth) {
  auth.signOut();
  const { store } = makeMutated();
  store.openRepo();
  const cond = makeConditional(true);
  cond.run();
}
"#;
    let result = resolve_files(&[
        ("src/factories.ts", factories),
        ("src/consumer.ts", consumer),
    ]);
    let calls = call_targets(&result, "src/consumer.ts");
    let bad: Vec<_> = calls
        .iter()
        .filter(|t| t.contains("signOut") || t.contains("openRepo") || t.contains(".run"))
        .collect();
    assert!(
        bad.is_empty(),
        "ambiguous alias / mutated local / conditional factory must abstain, got {bad:?}"
    );
}

#[test]
fn incremental_reuse_invalidates_consumer_when_factory_changes() {
    let factory_v1 = r#"
export function createStore() {
  return {
    openRepo() { return 1; },
  };
}
"#;
    let factory_v2 = r#"
export function altOpen() { return 2; }
export function createStore() {
  return {
    openRepo: altOpen,
  };
}
"#;
    let consumer = r#"
import { createStore } from './store';
export function run() {
  const s = createStore();
  s.openRepo();
}
"#;

    let exts_v1 = extract_all(&[("src/store.ts", factory_v1), ("src/consumer.ts", consumer)]);
    let mut r1 = Resolver::new();
    r1.index_extractions(&exts_v1);
    let res1 = r1
        .resolve_all_with_limits_reusing(&exts_v1, ResolutionLimits::default(), BTreeMap::new())
        .expect("v1 resolve");
    assert!(
        call_targets(&res1.result, "src/consumer.ts")
            .iter()
            .any(|t| t == "src/store.ts::createStore.openRepo"),
        "v1 should bind to createStore.openRepo"
    );

    // Now update only `src/store.ts`; `src/consumer.ts` is untouched and must
    // still be invalidated because its structural_types dependency bucket changed.
    let exts_v2 = extract_all(&[("src/store.ts", factory_v2), ("src/consumer.ts", consumer)]);
    let mut r2 = Resolver::new();
    r2.index_extractions(&exts_v2);

    let consumer_cached = res1
        .produced
        .get("src/consumer.ts")
        .expect("v1 produced entry for src/consumer.ts");
    assert!(
        !r2.dependencies_match(&consumer_cached.index_deps),
        "consumer.ts index_deps must be invalidated when factory's structural_types bucket changes"
    );

    let reusable: BTreeMap<_, _> = res1
        .produced
        .into_iter()
        .filter(|(path, entry)| {
            exts_v2
                .iter()
                .any(|e| e.file_path == *path && e.content_hash == entry.content_hash)
                && r2.dependencies_match(&entry.index_deps)
        })
        .collect();
    assert!(
        !reusable.contains_key("src/consumer.ts"),
        "consumer.ts must not be eligible for reuse after factory change"
    );

    let res2 = r2
        .resolve_all_with_limits_reusing(&exts_v2, ResolutionLimits::default(), reusable)
        .expect("v2 resolve");

    let v2_calls = call_targets(&res2.result, "src/consumer.ts");
    assert!(
        v2_calls.iter().any(|t| t == "src/store.ts::altOpen"),
        "v2 should invalidate consumer.ts and rebind to altOpen, got {v2_calls:?}"
    );
    assert!(res2
        .result
        .edges
        .iter()
        .filter(|e| e.source_file == "src/consumer.ts" && e.edge_kind == EdgeKind::Calls)
        .all(|e| matches!(
            e.resolution.as_deref(),
            Some(Resolution::ImportScoped { .. } | Resolution::SameFile { .. })
        )));
}
