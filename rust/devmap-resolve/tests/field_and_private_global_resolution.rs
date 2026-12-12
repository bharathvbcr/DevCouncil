//! Resolution of priority-language `SymbolKind::Field` accesses (Rust, Go,
//! TypeScript/TSX, Python) and private module-level `SymbolKind::Variable`
//! references (Rust, Go, TypeScript/TSX), plus call-target isolation.

use devmap_extract::extract_file;
use devmap_extract::model::EdgeKind;
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::resolver::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).expect("resolve")
}

fn has_edge(result: &ResolutionResult, kind: EdgeKind, source: &str, target: &str) -> bool {
    result
        .edges
        .iter()
        .any(|e| e.edge_kind == kind && e.source_symbol == source && e.target_symbol == target)
}

#[test]
fn rust_field_reads_and_private_globals_resolve_without_matching_methods_or_bare_calls() {
    let src = r#"
pub struct Inner {
    pub count: u32,
}

pub struct Engine {
    inner: Inner,
    value: u32,
}

impl Engine {
    pub fn only_method(&self) -> u32 {
        self.value
    }

    pub fn read_self(&self) -> u32 {
        let _ = self.only_method;
        self.inner.count + self.value
    }
}

static STATE: u32 = 7;

pub fn read_param(e: &Engine) -> u32 {
    count();
    e.value + STATE
}
"#;
    let res = resolve(&[("src/lib.rs", src)]);

    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/lib.rs::Engine.read_self",
            "src/lib.rs::Engine.value"
        ),
        "self.value resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/lib.rs::Engine.read_self",
            "src/lib.rs::Inner.count"
        ),
        "self.inner.count resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/lib.rs::read_param",
            "src/lib.rs::Engine.value"
        ),
        "param.value resolves to Field: {:?}",
        res.edges
    );
    assert!(
        !has_edge(
            &res,
            EdgeKind::References,
            "src/lib.rs::Engine.read_self",
            "src/lib.rs::Engine.only_method"
        ),
        "Rust value access `self.only_method` must NEVER bind to a Method: {:?}",
        res.edges
    );
    assert!(
        !has_edge(
            &res,
            EdgeKind::Calls,
            "src/lib.rs::read_param",
            "src/lib.rs::Inner.count"
        ),
        "bare call `count()` must NEVER bind to a Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/lib.rs::read_param",
            "src/lib.rs::STATE"
        ),
        "private Rust static resolves to Variable: {:?}",
        res.edges
    );
}

#[test]
fn go_field_reads_and_unexported_globals_resolve_without_bare_calls() {
    let files = [
        (
            "pkg/state.go",
            r#"package pkg

type Config struct {
	Host string
	port int
}

var defaultPort = 8080

func (c *Config) Addr() string {
	_ = c.port
	return c.Host
}
"#,
        ),
        (
            "pkg/use.go",
            r#"package pkg

func ReadConfig(c *Config) int {
	port()
	return c.port + defaultPort
}
"#,
        ),
    ];
    let res = resolve(&files);

    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "pkg/state.go::Config.Addr",
            "pkg/state.go::Config.Host"
        ),
        "c.Host resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "pkg/use.go::ReadConfig",
            "pkg/state.go::Config.port"
        ),
        "c.port resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "pkg/use.go::ReadConfig",
            "pkg/state.go::defaultPort"
        ),
        "same-package unexported Go var resolves to Variable: {:?}",
        res.edges
    );
    assert!(
        !has_edge(
            &res,
            EdgeKind::Calls,
            "pkg/use.go::ReadConfig",
            "pkg/state.go::Config.port"
        ),
        "bare call `port()` must NEVER bind to Field: {:?}",
        res.edges
    );
}

#[test]
fn typescript_field_reads_and_private_globals_resolve_without_bare_calls() {
    let src = r#"
export class Counter {
    private total: number = 0;

    read(): number {
        return this.total;
    }
}

let internalSeq = 0;

export function inspect(c: Counter): number {
    total();
    internalSeq += 1;
    return c.total + internalSeq;
}
"#;
    let res = resolve(&[("src/counter.ts", src)]);

    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/counter.ts::Counter.read",
            "src/counter.ts::Counter.total"
        ),
        "this.total resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/counter.ts::inspect",
            "src/counter.ts::Counter.total"
        ),
        "c.total resolves to Field: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "src/counter.ts::inspect",
            "src/counter.ts::internalSeq"
        ),
        "private TS module let resolves to Variable: {:?}",
        res.edges
    );
    assert!(
        !has_edge(
            &res,
            EdgeKind::Calls,
            "src/counter.ts::inspect",
            "src/counter.ts::Counter.total"
        ),
        "bare call `total()` must NEVER bind to Field: {:?}",
        res.edges
    );
}

#[test]
fn python_own_and_inherited_field_reads_resolve_via_c3_without_bare_calls() {
    let src = r#"
class Base:
    def __init__(self):
        self.base_val = 1

class Child(Base):
    own_val: int = 2

    def read_both(self):
        return self.own_val + self.base_val

def read_typed(c: Child):
    own_val()
    return c.base_val
"#;
    let res = resolve(&[("model.py", src)]);

    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "model.py::Child.read_both",
            "model.py::Child.own_val"
        ),
        "self.own_val resolves to Child.own_val: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "model.py::Child.read_both",
            "model.py::Base.base_val"
        ),
        "self.base_val resolves via C3 base to Base.base_val: {:?}",
        res.edges
    );
    assert!(
        has_edge(
            &res,
            EdgeKind::References,
            "model.py::read_typed",
            "model.py::Base.base_val"
        ),
        "c.base_val resolves via C3 base to Base.base_val: {:?}",
        res.edges
    );
    assert!(
        !has_edge(
            &res,
            EdgeKind::Calls,
            "model.py::read_typed",
            "model.py::Child.own_val"
        ),
        "bare call `own_val()` must NEVER bind to Field: {:?}",
        res.edges
    );
}
