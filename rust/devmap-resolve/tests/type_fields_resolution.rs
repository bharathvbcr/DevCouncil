//! Dedicated `type_fields` index resolution and `never_a_call_target` tests
//! across Rust, Go, TypeScript/TSX, and Python.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolve_all")
}

fn ref_targets(result: &ResolutionResult, from: &str) -> Vec<String> {
    let mut out: Vec<String> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::References && e.source_symbol == from)
        .map(|e| e.target_symbol.clone())
        .collect();
    out.sort();
    out
}

fn call_targets(result: &ResolutionResult, from: &str) -> Vec<String> {
    let mut out: Vec<String> = result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_symbol == from)
        .map(|e| e.target_symbol.clone())
        .collect();
    out.sort();
    out
}

#[test]
fn rust_field_reads_resolve_through_type_fields_and_deref_without_falling_back_to_methods() {
    let src = r#"
use std::ops::Deref;

struct Inner {
    count: u32,
}

impl Inner {
    fn only_method(&self) -> u32 { self.count }
}

struct Wrapper {
    inner: Inner,
}

impl Deref for Wrapper {
    type Target = Inner;
    fn deref(&self) -> &Self::Target { &self.inner }
}

fn read_direct(i: &Inner) -> u32 { i.count }
fn read_via_deref(w: &Wrapper) -> u32 { w.count }
fn read_method_name_as_field(i: &Inner) { let _ = i.only_method; }
"#;
    let result = resolve(&[("src/lib.rs", src)]);
    assert!(ref_targets(&result, "src/lib.rs::Inner.only_method")
        .contains(&"src/lib.rs::Inner.count".to_string()));
    assert!(ref_targets(&result, "src/lib.rs::read_direct")
        .contains(&"src/lib.rs::Inner.count".to_string()));
    assert!(
        ref_targets(&result, "src/lib.rs::read_via_deref")
            .contains(&"src/lib.rs::Inner.count".to_string()),
        "deref chain should resolve Inner.count: {:?}",
        ref_targets(&result, "src/lib.rs::read_via_deref")
    );
    assert!(
        !ref_targets(&result, "src/lib.rs::read_method_name_as_field")
            .contains(&"src/lib.rs::Inner.only_method".to_string()),
        "Rust non-call value receiver must not fall back to type_methods: {:?}",
        ref_targets(&result, "src/lib.rs::read_method_name_as_field")
    );
}

#[test]
fn go_typescript_and_python_field_reads_resolve_via_type_fields_including_python_c3_mro() {
    let go = resolve(&[(
        "p/svc.go",
        "package p\ntype Box struct { val int }\nfunc (b *Box) Get() int { return b.val }\n\
         func Use(b *Box) int { fn := b.Get; _ = fn; return b.val }\n",
    )]);
    assert!(
        ref_targets(&go, "p/svc.go::Box.Get").contains(&"p/svc.go::Box.val".to_string()),
        "Go receiver field read resolves: {:?}",
        ref_targets(&go, "p/svc.go::Box.Get")
    );
    assert!(
        ref_targets(&go, "p/svc.go::Use").contains(&"p/svc.go::Box.val".to_string()),
        "Go typed param field read resolves"
    );
    assert!(
        ref_targets(&go, "p/svc.go::Use").contains(&"p/svc.go::Box.Get".to_string()),
        "Go method value still falls back to type_methods"
    );

    let ts = resolve(&[(
        "src/app.ts",
        "export interface Card { title: string }\n\
         class Box { constructor(private size: number) {} area(): number { return this.size; } }\n\
         export function show(c: Card, b: Box): string { return c.title + b.area(); }\n",
    )]);
    assert!(
        ref_targets(&ts, "src/app.ts::Box.area").contains(&"src/app.ts::Box.size".to_string()),
        "TS this.size resolves to constructor parameter property Field"
    );
    assert!(
        ref_targets(&ts, "src/app.ts::show").contains(&"src/app.ts::Card.title".to_string()),
        "TS interface property signature resolves via type_fields"
    );

    let py = resolve(&[(
        "app.py",
        "class Base:\n    shared: int = 1\n\nclass Child(Base):\n    def read(self):\n        return self.shared\n\n\
         def use(c: Child):\n    return c.shared\n",
    )]);
    assert!(
        ref_targets(&py, "app.py::Child.read").contains(&"app.py::Base.shared".to_string()),
        "Python self.shared resolves through C3 MRO via python_field_on: {:?}",
        ref_targets(&py, "app.py::Child.read")
    );
    assert!(
        ref_targets(&py, "app.py::use").contains(&"app.py::Base.shared".to_string()),
        "Python typed receiver c.shared resolves through C3 MRO: {:?}",
        ref_targets(&py, "app.py::use")
    );
}

#[test]
fn bare_calls_never_target_fields_in_rust_go_ts_or_python() {
    let rs = resolve(&[(
        "src/lib.rs",
        "struct S { unique_field_rs: u32 }\nfn caller() { unique_field_rs(); }\n",
    )]);
    assert!(!call_targets(&rs, "src/lib.rs::caller")
        .iter()
        .any(|t| t.ends_with("unique_field_rs")));

    let go = resolve(&[(
        "p/a.go",
        "package p\ntype S struct { UniqueFieldGo int }\nfunc Caller() { UniqueFieldGo() }\n",
    )]);
    assert!(!call_targets(&go, "p/a.go::Caller")
        .iter()
        .any(|t| t.ends_with("UniqueFieldGo")));

    let ts = resolve(&[(
        "src/a.ts",
        "class S { uniqueFieldTs = 1; }\nexport function caller() { uniqueFieldTs(); }\n",
    )]);
    assert!(!call_targets(&ts, "src/a.ts::caller")
        .iter()
        .any(|t| t.ends_with("uniqueFieldTs")));

    let py = resolve(&[(
        "a.py",
        "class S:\n    unique_field_py = 1\n\ndef caller():\n    return unique_field_py()\n",
    )]);
    assert!(!call_targets(&py, "a.py::caller")
        .iter()
        .any(|t| t.ends_with("unique_field_py")));
}

/// A warm build reuses an unchanged reader only while every index bucket it
/// read still has the fingerprint it had. A field lookup reads `type_fields`,
/// so a derived type declaring a field it used to inherit must invalidate the
/// reader that resolved the inherited one: the warm edge has to move to the
/// derived field, as a cold build's does.
#[test]
fn a_warm_build_moves_an_inherited_field_edge_when_the_derived_type_declares_it() {
    use devmap_resolve::resolver::{ResolveReuse, ReusedFileResolution};
    use devmap_resolve::ResolutionLimits;
    use std::collections::BTreeMap;

    fn build(
        files: &[(&str, &str)],
        reused: BTreeMap<String, ReusedFileResolution>,
    ) -> ResolveReuse {
        let extractions: Vec<_> = files
            .iter()
            .map(|(path, src)| extract_file(path, src))
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        resolver
            .resolve_all_with_limits_reusing(&extractions, ResolutionLimits::default(), reused)
            .expect("resolve")
    }

    let reader = "package p\nfunc Use(c *Child) int { return c.X }\n";
    let before = "package p\ntype Base struct { X int }\ntype Child struct { Base }\n";
    let after = "package p\ntype Base struct { X int }\ntype Child struct { Base\n X int }\n";

    let cold_v1 = build(
        &[("p/models.go", before), ("p/reader.go", reader)],
        BTreeMap::new(),
    );
    assert!(
        ref_targets(&cold_v1.result, "p/reader.go::Use")
            .contains(&"p/models.go::Base.X".to_string()),
        "precondition: the cold build resolves c.X to the promoted field: {:?}",
        ref_targets(&cold_v1.result, "p/reader.go::Use")
    );

    let v2 = [("p/models.go", after), ("p/reader.go", reader)];
    let cold_targets = ref_targets(&build(&v2, BTreeMap::new()).result, "p/reader.go::Use");
    assert!(
        cold_targets.contains(&"p/models.go::Child.X".to_string()),
        "precondition: the cold build resolves c.X to the declared field: {cold_targets:?}"
    );

    let warm_v2 = build(&v2, cold_v1.produced);
    assert_eq!(
        ref_targets(&warm_v2.result, "p/reader.go::Use"),
        cold_targets,
        "the warm build must not keep the stale promoted-field edge"
    );
}
