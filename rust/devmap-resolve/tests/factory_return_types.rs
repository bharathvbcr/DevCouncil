//! A value built by a factory is typed by what the factory says it returns.
//!
//! `w := NewWorker()` in Go, `const svc = createService()` in a TypeScript
//! service module and `w = make_worker()` with `-> Worker` in Python are each
//! the idiomatic constructor of their language, and the value they build had
//! no type: the initializer was a call to a *function*, and only a class name
//! typed a receiver. Every method called on such a value had no caller. On
//! scholarlm, 74 Go package vars are built this way.
//!
//! The extractor records the return type the callee's declaration writes
//! (`ExtractedSymbol::return_type`); the resolver finds the callee by the same
//! rungs the call ladder trusts and keeps only a single indexed class.

use devmap_extract::extract_file;
use devmap_extract::model::Extraction;
use devmap_resolve::Resolver;

fn calls_from(files: &[(&str, &str)], source: &str) -> Vec<String> {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver
        .resolve_all(&extractions)
        .expect("resolution")
        .edges
        .into_iter()
        .filter(|edge| edge.source_symbol == source && format!("{:?}", edge.edge_kind) == "Calls")
        .map(|edge| edge.target_symbol)
        .collect()
}

const GO_REGISTRY: &str = "\
package reg

type Registry struct{}

func NewRegistry() *Registry { return &Registry{} }

func Open() (*Registry, error) { return &Registry{}, nil }

func (r *Registry) Zzadd() {}
";

#[test]
fn a_go_local_built_by_a_package_factory_dispatches_to_its_type() {
    let caller = "\
package reg

func Register() {
	w := NewRegistry()
	w.Zzadd()
}
";
    let targets = calls_from(
        &[
            ("reg/registry.go", GO_REGISTRY),
            ("reg/register.go", caller),
        ],
        "reg/register.go::Register",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "reg/registry.go::Registry.Zzadd"),
        "got {targets:?}"
    );
}

#[test]
fn a_go_package_var_built_by_a_factory_types_every_file_of_its_package() {
    let decl = "\
package reg

var defaultRegistry = NewRegistry()
";
    let caller = "\
package reg

func Register() {
	defaultRegistry.Zzadd()
}
";
    let targets = calls_from(
        &[
            ("reg/registry.go", GO_REGISTRY),
            ("reg/default.go", decl),
            ("reg/register.go", caller),
        ],
        "reg/register.go::Register",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "reg/registry.go::Registry.Zzadd"),
        "got {targets:?}"
    );
}

#[test]
fn a_go_package_var_built_by_a_composite_literal_types_a_sibling_file() {
    let decl = "\
package reg

var defaultRegistry = &Registry{}
";
    let caller = "\
package reg

func Register() {
	defaultRegistry.Zzadd()
}
";
    let targets = calls_from(
        &[
            ("reg/registry.go", GO_REGISTRY),
            ("reg/default.go", decl),
            ("reg/register.go", caller),
        ],
        "reg/register.go::Register",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "reg/registry.go::Registry.Zzadd"),
        "got {targets:?}"
    );
}

#[test]
fn a_go_var_declared_in_a_function_is_typed_by_its_factory() {
    let caller = "\
package reg

func Register() {
	var w = NewRegistry()
	w.Zzadd()
}
";
    let targets = calls_from(
        &[
            ("reg/registry.go", GO_REGISTRY),
            ("reg/register.go", caller),
        ],
        "reg/register.go::Register",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "reg/registry.go::Registry.Zzadd"),
        "got {targets:?}"
    );
}

#[test]
fn a_ts_local_built_by_an_imported_factory_dispatches_to_its_class() {
    let service = "\
export class Svc {
  zzclear() {}
}
export function makeSvc(): Svc {
  return new Svc();
}
";
    let caller = "\
import { makeSvc } from './service';
export function Panel() {
  const s = makeSvc();
  s.zzclear();
}
";
    let targets = calls_from(
        &[("src/service.ts", service), ("src/Panel.tsx", caller)],
        "src/Panel.tsx::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/service.ts::Svc.zzclear"),
        "got {targets:?}"
    );
}

#[test]
fn a_ts_singleton_built_by_a_factory_types_its_importers() {
    let service = "\
export class Svc {
  zzclear() {}
}
function createService(): Svc {
  return new Svc();
}
export const svc = createService();
";
    let caller = "\
import { svc } from './service';
export function Panel() {
  svc.zzclear();
}
";
    let targets = calls_from(
        &[("src/service.ts", service), ("src/Panel.tsx", caller)],
        "src/Panel.tsx::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/service.ts::Svc.zzclear"),
        "got {targets:?}"
    );
}

#[test]
fn a_ts_static_factory_types_its_value() {
    let service = "\
export class Svc {
  static create(): Svc {
    return new Svc();
  }
  zzclear() {}
}
";
    let caller = "\
import { Svc } from './service';
export function Panel() {
  const s = Svc.create();
  s.zzclear();
}
";
    let targets = calls_from(
        &[("src/service.ts", service), ("src/Panel.tsx", caller)],
        "src/Panel.tsx::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/service.ts::Svc.zzclear"),
        "got {targets:?}"
    );
}

#[test]
fn a_python_local_built_by_a_factory_dispatches_to_its_class() {
    let source = "\
class Worker:
    def zzrun(self):
        pass

def make_worker() -> Worker:
    return Worker()

def handle():
    w = make_worker()
    w.zzrun()
";
    let targets = calls_from(&[("pkg/work.py", source)], "pkg/work.py::handle");
    assert!(
        targets.iter().any(|t| t == "pkg/work.py::Worker.zzrun"),
        "got {targets:?}"
    );
}

#[test]
fn a_python_factory_reached_through_its_module_types_the_value() {
    let factories = "\
class Worker:
    def zzrun(self):
        pass

def make() -> 'Worker':
    return Worker()
";
    let caller = "\
from pkg import factories

def handle():
    w = factories.make()
    w.zzrun()
";
    let targets = calls_from(
        &[
            ("pkg/__init__.py", ""),
            ("pkg/factories.py", factories),
            ("app/caller.py", caller),
        ],
        "app/caller.py::handle",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "pkg/factories.py::Worker.zzrun"),
        "got {targets:?}"
    );
}

#[test]
fn a_rust_free_factory_and_a_self_returning_associated_fn_type_their_values() {
    let source = "\
pub struct Svc;
impl Svc {
    pub fn open(path: &str) -> Self { Svc }
    pub fn zzrun(&self) {}
}
pub fn make() -> Svc { Svc }
pub fn caller() {
    let a = make();
    a.zzrun();
    let b = Svc::open(\"p\");
    b.zzrun();
}
";
    let extractions = vec![extract_file("src/lib.rs", source)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let edges = resolver
        .resolve_all(&extractions)
        .expect("resolution")
        .edges;
    let hits = edges
        .iter()
        .filter(|edge| {
            edge.source_symbol == "src/lib.rs::caller"
                && edge.target_symbol == "src/lib.rs::Svc.zzrun"
        })
        .count();
    assert!(hits >= 1, "got {:?}", edges);
}

/// Found on scholarlm's `TestExtraProviders`: one test function, one `p` per
/// `t.Run` closure, each built by a different provider factory. The
/// extractor once gave every use of `p` the *first* assignment's initializer,
/// so the IEEE subtest's `p.Search()` was typed as the DBLP provider.
#[test]
fn each_subtest_closure_types_its_own_rebinding_of_a_name() {
    let providers = "\
package search

type DBLP struct{}
type IEEE struct{}

func NewDBLP() *DBLP { return &DBLP{} }
func NewIEEE() *IEEE { return &IEEE{} }

func (d *DBLP) Zzsearch() {}
func (i *IEEE) Zzsearch() {}
";
    let test = "\
package search

import \"testing\"

func TestProviders(t *testing.T) {
	t.Run(\"dblp\", func(t *testing.T) {
		p := NewDBLP()
		p.Zzsearch()
	})
	t.Run(\"ieee\", func(t *testing.T) {
		p := NewIEEE()
		p.Zzsearch()
	})
}
";
    let targets = calls_from(
        &[
            ("search/providers.go", providers),
            ("search/providers_test.go", test),
        ],
        "search/providers_test.go::TestProviders",
    );
    for expected in [
        "search/providers.go::DBLP.Zzsearch",
        "search/providers.go::IEEE.Zzsearch",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "{expected} missing: {targets:?}"
        );
    }
}

/// Found on DevCouncil and GitPulse: `b = b.step()` re-assigns a builder from
/// itself. A position-aware lookup that took the nearest assignment lost the
/// constructor behind it; the step is passed over.
#[test]
fn a_builder_reassigned_from_itself_keeps_its_constructors_type() {
    let source = "\
pub struct Builder;
impl Builder {
    pub fn new() -> Self { Builder }
    pub fn center(self) -> Self { self }
    pub fn zzbuild(&self) {}
}
pub fn make() {
    let mut b = Builder::new();
    b = b.center();
    b.zzbuild();
}
";
    let extractions = vec![extract_file("src/lib.rs", source)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let edges = resolver
        .resolve_all(&extractions)
        .expect("resolution")
        .edges;
    assert!(
        edges
            .iter()
            .any(|edge| edge.source_symbol == "src/lib.rs::make"
                && edge.target_symbol == "src/lib.rs::Builder.zzbuild"),
        "got {:?}",
        edges
            .iter()
            .filter(|edge| edge.source_symbol == "src/lib.rs::make")
            .map(|edge| &edge.target_symbol)
            .collect::<Vec<_>>()
    );
}

/// Both shapes found on real corpora after the first cut of the rule: a
/// binding named like the first segment of its constructor's path
/// (`let mut lexical = lexical::store::Builder::new()`, DevCouncil's dc-grep)
/// is not a reassignment from itself, and a builder step written across lines
/// (GitPulse's tauri `window = window\n.center()`) is one.
#[test]
fn a_path_sharing_the_bindings_name_and_a_multiline_step_are_read_correctly() {
    let store = "\
pub struct Builder;
impl Builder {
    pub fn new() -> Self { Builder }
    pub fn center(self) -> Self { self }
    pub fn zzadd(&mut self) {}
}
";
    let index = "\
pub fn build() {
    let mut store = store::Builder::new();
    store = store
        .center();
    store.zzadd();
}
";
    let targets = calls_from(
        &[
            ("src/store.rs", store),
            ("src/index.rs", index),
            ("src/lib.rs", "mod store;\nmod index;\n"),
        ],
        "src/index.rs::build",
    );
    assert!(
        targets.iter().any(|t| t == "src/store.rs::Builder.zzadd"),
        "got {targets:?}"
    );
}

/// Found on GitPulse's vendored muda: `let wrapped = spawn(move || {
/// wrapped.snapshot(); wrapped })` shadows `wrapped`, and the closure moves
/// in the *earlier* one. The right-hand side runs before the new name is bound.
#[test]
fn a_use_inside_a_shadowing_let_reads_the_earlier_binding() {
    let kinds = "\
pub struct Wrapper;
impl Wrapper {
    pub fn new() -> Self { Wrapper }
    pub fn zzsnapshot(&self) {}
}
";
    let test = "\
pub fn project() {
    let wrapped = Wrapper::new();
    let wrapped = std::thread::spawn(move || {
        wrapped.zzsnapshot();
        wrapped
    })
    .join()
    .unwrap();
}
";
    let targets = calls_from(
        &[
            ("src/kinds.rs", kinds),
            ("src/snapshot.rs", test),
            ("src/lib.rs", "mod kinds;\nmod snapshot;\n"),
        ],
        "src/snapshot.rs::project",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/kinds.rs::Wrapper.zzsnapshot"),
        "got {targets:?}"
    );
}

/// A Rust closure captures when it is created, and the right-hand side is
/// evaluated before the assignment — so even a closure in a *reassignment*
/// reads the earlier value, unlike a Go, JavaScript or Python closure.
#[test]
fn a_rust_closure_in_a_reassignment_reads_the_earlier_value() {
    let kinds = "\
pub struct Old;
pub struct Wrapper;
impl Old {
    pub fn new() -> Self { Old }
    pub fn zzrun(&self) {}
}
impl Wrapper {
    pub fn zzrun(&self) {}
}
pub fn make<F: Fn()>(f: F) -> Wrapper { f(); Wrapper }
";
    let caller = "\
use crate::kinds::{make, Old};
pub fn swap() {
    let mut w = Old::new();
    w = make(|| w.zzrun());
}
";
    let targets = calls_from(
        &[
            ("src/kinds.rs", kinds),
            ("src/swap.rs", caller),
            ("src/lib.rs", "mod kinds;\nmod swap;\n"),
        ],
        "src/swap.rs::swap",
    );
    assert!(
        targets.iter().any(|t| t == "src/kinds.rs::Old.zzrun"),
        "got {targets:?}"
    );
    assert!(
        !targets.iter().any(|t| t == "src/kinds.rs::Wrapper.zzrun"),
        "the closure captured `w` before the assignment: {targets:?}"
    );
}

/// Go's `:=` is a Rust `let`: the inner `c` is in scope only after its
/// statement, so the closure inside its right-hand side captures the outer `c`.
#[test]
fn a_closure_inside_a_go_short_var_declaration_reads_the_outer_variable() {
    let client = "\
package app

type Client struct{}
type Wrapped struct{}

func NewClient() *Client { return &Client{} }
func Wrap(f func()) *Wrapped { return &Wrapped{} }

func (c *Client) Zzping() {}
func (w *Wrapped) Zzping() {}
";
    let caller = "\
package app

import \"testing\"

func TestPing(t *testing.T) {
	c := NewClient()
	t.Run(\"inner\", func(t *testing.T) {
		c := Wrap(func() { c.Zzping() })
		_ = c
	})
}
";
    let targets = calls_from(
        &[("app/client.go", client), ("app/client_test.go", caller)],
        "app/client_test.go::TestPing",
    );
    assert!(
        targets.iter().any(|t| t == "app/client.go::Client.Zzping"),
        "got {targets:?}"
    );
    assert!(
        !targets.iter().any(|t| t == "app/client.go::Wrapped.Zzping"),
        "the inner `c` is not in scope inside its own initializer: {targets:?}"
    );
}

/// The exception: a JavaScript closure over a *reassigned* variable reads it
/// when it runs, after the assignment, so `s = makeSvc(() => s.zzrun())` calls
/// the new value's method — and a direct `t = wrap(t)` reads the old one.
#[test]
fn a_closure_over_a_reassigned_variable_reads_the_new_value() {
    let svc = "\
export class Svc { zzrun() {} }
export class Old { zzrun() {} zzwrap() {} }
export function makeSvc(cb: () => void): Svc { return new Svc(); }
";
    let caller = "\
import { Svc, Old, makeSvc } from './svc';
export function Panel() {
  let s = new Old();
  s = makeSvc(() => s.zzrun());
  let t = new Old();
  t = makeSvc(t.zzwrap());
}
";
    let targets = calls_from(
        &[("src/svc.ts", svc), ("src/Panel.ts", caller)],
        "src/Panel.ts::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/svc.ts::Old.zzwrap"),
        "the direct use reads the old value: {targets:?}"
    );
    assert!(
        !targets.iter().any(|t| t == "src/svc.ts::Old.zzrun"),
        "the closure runs after `s` is reassigned: {targets:?}"
    );
}

/// Found on DevCouncil's dc-evidence and GitPulse's vendored dc-store: a
/// struct literal's field initializer carries the binding's name too, and is
/// nearer the use than the literal's type.
#[test]
fn a_struct_literal_is_typed_by_its_type_not_by_a_fields_initializer() {
    let source = "\
pub struct Scanner<'a> { bytes: &'a [u8], pos: usize }
impl<'a> Scanner<'a> {
    pub fn zzpeek(&self) {}
}
pub fn check(text: &str) {
    let mut scanner = Scanner {
        bytes: text.as_bytes(),
        pos: 0,
    };
    scanner.zzpeek();
}
";
    // A second `Scanner` keeps the index-time class map from answering, so
    // the use is typed by its own binding, as on the corpus that found it.
    let targets = calls_from(
        &[
            ("src/json.rs", source),
            ("src/other.rs", "pub struct Scanner;\n"),
        ],
        "src/json.rs::check",
    );
    assert!(
        targets.iter().any(|t| t == "src/json.rs::Scanner.zzpeek"),
        "got {targets:?}"
    );
}

/// Found on GitPulse's `pipe_drain.rs` and DevCouncil's `protocol.rs`: a
/// chain's outer link (`.expect`, `.with_cancel`) starts where its receiver
/// starts, so it is the *earliest* candidate in its statement. The value is
/// typed by the chain's root, the constructor.
#[test]
fn a_constructor_chain_is_typed_by_its_root() {
    let source = "\
pub struct PipeDrain;
impl PipeDrain {
    pub fn new(cap: usize) -> Result<Self, ()> { Ok(PipeDrain) }
    pub fn zzdrain(&mut self) {}
}
pub fn run() {
    let mut drain = PipeDrain::new(32).expect(\"drain\");
    drain.zzdrain();
}
";
    let targets = calls_from(
        &[
            ("src/pipe.rs", source),
            ("src/other.rs", "pub struct PipeDrain;\n"),
        ],
        "src/pipe.rs::run",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/pipe.rs::PipeDrain.zzdrain"),
        "got {targets:?}"
    );
}

#[test]
fn a_go_name_keeps_the_type_its_declaration_gave_it() {
    // Go fixes a variable's type where it is declared: `p := NewDBLP()` makes
    // `p` a `*DBLP`, and `p = NewIEEE()` on another branch does not compile. So
    // reassignment cannot change what `p.Zzsearch()` means — the old fixture
    // (`p = NewIEEE()`) was not a Go program, and the abstention it asserted was
    // the name-based ladder's, not the language's.
    let providers = "\
package search

type DBLP struct{}
type IEEE struct{}

func NewDBLP() *DBLP { return &DBLP{} }
func NewIEEE() *IEEE { return &IEEE{} }

func (d *DBLP) Zzsearch() {}
func (i *IEEE) Zzsearch() {}
";
    let caller = "\
package search

func pick(again bool) {
	p := NewDBLP()
	if again {
		p = NewDBLP()
	}
	p.Zzsearch()
}
";
    let targets = calls_from(
        &[
            ("search/providers.go", providers),
            ("search/pick.go", caller),
        ],
        "search/pick.go::pick",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "search/providers.go::DBLP.Zzsearch"),
        "got {targets:?}"
    );
    assert!(
        !targets
            .iter()
            .any(|t| t == "search/providers.go::IEEE.Zzsearch"),
        "got {targets:?}"
    );
}

// ---- refusals ----

#[test]
fn a_go_tuple_result_types_by_position() {
    let caller = "\
package reg

func Register() {
	w, err := Open()
	_ = err
	w.Zzadd()
	err.Zzadd()
}
";
    let targets = calls_from(
        &[
            ("reg/registry.go", GO_REGISTRY),
            ("reg/register.go", caller),
        ],
        "reg/register.go::Register",
    );
    // `(T, error)` names no *single* value, so the factory rung still declines
    // it; the Go type evaluator reads the declared results by position. `w` is
    // the first result, and `err` — the second — does not type as a `Registry`.
    let adds = targets
        .iter()
        .filter(|t| *t == "reg/registry.go::Registry.Zzadd")
        .count();
    assert_eq!(adds, 1, "only `w.Zzadd()`, not `err.Zzadd()`: {targets:?}");
}

#[test]
fn an_async_factory_is_not_its_awaited_type() {
    let service = "\
export class Svc {
  zzclear() {}
}
export async function loadSvc(): Promise<Svc> {
  return new Svc();
}
";
    let caller = "\
import { loadSvc } from './service';
export function Panel() {
  const s = loadSvc();
  s.zzclear();
}
";
    let targets = calls_from(
        &[("src/service.ts", service), ("src/Panel.tsx", caller)],
        "src/Panel.tsx::Panel",
    );
    assert!(
        !targets.iter().any(|t| t == "src/service.ts::Svc.zzclear"),
        "a Promise is not a Svc, got {targets:?}"
    );
}

#[test]
fn a_parameter_named_like_the_factory_is_not_the_factory() {
    let service = "\
export class Svc {
  zzclear() {}
}
export function makeSvc(): Svc {
  return new Svc();
}
";
    let caller = "\
import { makeSvc } from './service';
export function Panel(makeSvc) {
  const s = makeSvc();
  s.zzclear();
}
";
    let targets = calls_from(
        &[("src/service.ts", service), ("src/Panel.tsx", caller)],
        "src/Panel.tsx::Panel",
    );
    assert!(
        !targets.iter().any(|t| t == "src/service.ts::Svc.zzclear"),
        "the parameter shadows the import, got {targets:?}"
    );
}

#[test]
fn a_return_type_two_files_declare_types_nothing() {
    let a = "export class Svc { zzclear() {} }\n";
    let b = "export class Svc { zzclear() {} }\n";
    let factory = "\
import { Svc } from './a';
export function makeSvc(): Svc {
  return new Svc();
}
";
    let caller = "\
import { makeSvc } from './factory';
export function Panel() {
  const s = makeSvc();
  s.zzclear();
}
";
    let targets = calls_from(
        &[
            ("src/a.ts", a),
            ("src/b.ts", b),
            ("src/factory.ts", factory),
            ("src/Panel.tsx", caller),
        ],
        "src/Panel.tsx::Panel",
    );
    assert!(
        !targets.iter().any(|t| t.ends_with("Svc.zzclear")),
        "`Svc` names two classes, got {targets:?}"
    );
}

/// Found on scholarlm: one subtest builds `client` from a composite literal, a
/// later one from the package factory, and the corpus declares a `Client` in
/// another package too. The later closure's own `client := NewClient()` is the
/// binding its calls see, and its `Client` is the one its own package declares
/// — the same reading the composite literal beside it gets.
#[test]
fn a_factory_binding_in_a_later_subtest_survives_an_earlier_literal_one() {
    let other = "\
package rpc

type Client struct{}

func (c *Client) Zzdial() {}
";
    let client = "\
package llm

type Client struct{ url string }

func NewClient() *Client { return &Client{} }

func (c *Client) Zzhealth() {}
func (c *Client) Zzembed() {}
";
    let test = "\
package llm

import (
	\"net/http\"
	\"testing\"
)

func TestHelpers(t *testing.T) {
	t.Run(\"literal\", func(t *testing.T) {
		client := &Client{url: \"://bad\"}
		client.Zzhealth()
		client = &Client{url: \"http://x\"}
		client.Zzhealth()
	})
	t.Run(\"factory\", func(t *testing.T) {
		server := serve(t, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case \"/a\":
				w.WriteHeader(400)
			default:
				http.NotFound(w, r)
			}
		}))
		defer server.Close()
		client := NewClient()
		client.Zzembed()
	})
}
";
    let targets = calls_from(
        &[
            ("rpc/client.go", other),
            ("llm/client.go", client),
            ("llm/client_test.go", test),
        ],
        "llm/client_test.go::TestHelpers",
    );
    assert!(
        !targets.iter().any(|t| t.starts_with("rpc/")),
        "the other package's `Client` is not this one: {targets:?}"
    );
    for expected in [
        "llm/client.go::Client.Zzhealth",
        "llm/client.go::Client.Zzembed",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "{expected} missing: {targets:?}"
        );
    }
}

/// The other half: `llm.NewClient()` returns `llm`'s `Client`, and a caller in
/// a package that declares a `Client` of its own reads that name as its own
/// type. Handing the bare name across the package boundary would dispatch on
/// the wrong one.
#[test]
fn a_factory_type_name_the_callers_package_redeclares_types_nothing() {
    let llm = "\
package llm

type Client struct{}

func NewClient() *Client { return &Client{} }

func (c *Client) Zzembed() {}
";
    let api = "\
package api

import \"example.com/app/llm\"

type Client struct{}

func (c *Client) Zzembed() {}

func Handle() {
	c := llm.NewClient()
	c.Zzembed()
}
";
    let targets = calls_from(
        &[("llm/client.go", llm), ("api/handler.go", api)],
        "api/handler.go::Handle",
    );
    assert!(
        !targets
            .iter()
            .any(|t| t == "api/handler.go::Client.Zzembed"),
        "`c` is llm's Client, not api's: {targets:?}"
    );
}

#[test]
fn a_rust_builder_method_chain_propagates_receiver_type() {
    let builder_src = "\
pub struct RequestBuilder {
    url: String,
}

impl RequestBuilder {
    pub fn new() -> Self {
        Self { url: String::new() }
    }
    pub fn header(&mut self, _k: &str, _v: &str) -> &mut Self {
        self
    }
    pub fn send(&self) {}
}

pub fn make_request() {
    let mut b = RequestBuilder::new();
    b.header(\"Accept\", \"json\").send();
}
";
    let targets = calls_from(&[("src/req.rs", builder_src)], "src/req.rs::make_request");
    assert!(
        targets
            .iter()
            .any(|t| t == "src/req.rs::RequestBuilder.send"),
        "chained builder call .header().send() must resolve to RequestBuilder.send: {targets:?}"
    );
}

#[test]
fn a_rust_chained_variable_initializer_propagates_receiver_type() {
    let builder_src = "\
pub struct ConfigBuilder {
    timeout: u32,
}

impl ConfigBuilder {
    pub fn builder() -> Self {
        Self { timeout: 30 }
    }
    pub fn timeout(mut self, t: u32) -> Self {
        self.timeout = t;
        self
    }
    pub fn build(&self) {}
}

pub fn configure() {
    let c = ConfigBuilder::builder().timeout(60);
    c.build();
}
";
    let targets = calls_from(
        &[("src/config.rs", builder_src)],
        "src/config.rs::configure",
    );
    assert!(
        targets.iter().any(|t| t == "src/config.rs::ConfigBuilder.build"),
        "variable initialized from chained builder must resolve .build() to ConfigBuilder.build: {targets:?}"
    );
}

#[test]
fn a_typescript_method_chain_propagates_receiver_type() {
    let ts_src = "\
class QueryBuilder {
    where(field: string): this {
        return this;
    }
    execute(): void {}
}

function runQuery() {
    const q = new QueryBuilder();
    q.where('id').execute();
}
";
    let targets = calls_from(&[("src/query.ts", ts_src)], "src/query.ts::runQuery");
    assert!(
        targets
            .iter()
            .any(|t| t == "src/query.ts::QueryBuilder.execute"),
        "TypeScript chained method call must resolve to QueryBuilder.execute: {targets:?}"
    );
}

#[test]
fn adversarial_deep_builder_chain_depth_12() {
    let builder_src = "\
pub struct ChainBuilder { count: u32 }
impl ChainBuilder {
    pub fn new() -> Self { Self { count: 0 } }
    pub fn m1(self) -> Self { self }
    pub fn m2(self) -> Self { self }
    pub fn m3(self) -> Self { self }
    pub fn m4(self) -> Self { self }
    pub fn m5(self) -> Self { self }
    pub fn m6(self) -> Self { self }
    pub fn m7(self) -> Self { self }
    pub fn m8(self) -> Self { self }
    pub fn m9(self) -> Self { self }
    pub fn m10(self) -> Self { self }
    pub fn m11(self) -> Self { self }
    pub fn m12(self) -> Self { self }
    pub fn finish(&self) {}
}

pub fn test_deep_chain() {
    let b = ChainBuilder::new();
    b.m1().m2().m3().m4().m5().m6().m7().m8().m9().m10().m11().m12().finish();
}
";
    let targets = calls_from(
        &[("src/chain.rs", builder_src)],
        "src/chain.rs::test_deep_chain",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/chain.rs::ChainBuilder.finish"),
        "depth 12 chain must resolve to ChainBuilder.finish: {targets:?}"
    );
}

#[test]
fn adversarial_cyclic_receiver_chain() {
    let src = "\
pub struct TypeA;
pub struct TypeB;

impl TypeA {
    pub fn new() -> Self { Self }
    pub fn to_b(self) -> TypeB { TypeB }
    pub fn a_done(&self) {}
}

impl TypeB {
    pub fn to_a(self) -> TypeA { TypeA }
    pub fn b_done(&self) {}
}

pub fn test_cyclic() {
    let a: TypeA = TypeA;
    a.to_b().to_a().to_b().to_a().a_done();
    let a2: TypeA = TypeA;
    a2.to_b().to_a().to_b().b_done();
}
";
    let targets = calls_from(&[("src/cyclic.rs", src)], "src/cyclic.rs::test_cyclic");
    assert!(
        targets.iter().any(|t| t == "src/cyclic.rs::TypeA.a_done"),
        "cyclic chain to A must resolve to TypeA.a_done: {targets:?}"
    );
    assert!(
        targets.iter().any(|t| t == "src/cyclic.rs::TypeB.b_done"),
        "cyclic chain to B must resolve to TypeB.b_done: {targets:?}"
    );
}

#[test]
fn adversarial_shadowing_scope_builder() {
    let src = "\
pub struct OuterBuilder;
pub struct InnerBuilder;

impl OuterBuilder {
    pub fn new() -> Self { Self }
    pub fn step(self) -> Self { self }
    pub fn outer_action(&self) {}
}

impl InnerBuilder {
    pub fn new() -> Self { Self }
    pub fn step(self) -> Self { self }
    pub fn inner_action(&self) {}
}

pub fn test_shadow() {
    let b = OuterBuilder::new();
    {
        let b = InnerBuilder::new();
        b.step().inner_action();
    }
    b.step().outer_action();
}
";
    let targets = calls_from(&[("src/shadow.rs", src)], "src/shadow.rs::test_shadow");
    assert!(
        targets
            .iter()
            .any(|t| t == "src/shadow.rs::InnerBuilder.inner_action"),
        "inner shadow must resolve to InnerBuilder.inner_action: {targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/shadow.rs::OuterBuilder.outer_action"),
        "outer builder must resolve to OuterBuilder.outer_action: {targets:?}"
    );
}

#[test]
fn adversarial_non_builder_unrelated_types_do_not_falsely_propagate() {
    let src = "\
pub struct ParentService { id: u32 }
pub struct ChildWorker { id: u32 }

impl ParentService {
    pub fn new() -> Self { Self { id: 1 } }
    pub fn get_worker(&self) -> ChildWorker { ChildWorker { id: 2 } }
    pub fn parent_exclusive(&self) {}
    pub fn common_name(&self) {}
}

impl ChildWorker {
    pub fn work(&self) {}
    pub fn common_name(&self) {}
}

pub fn test_unrelated() {
    let p = ParentService::new();
    p.get_worker().work();
    p.get_worker().common_name();
}
";
    let targets = calls_from(
        &[("src/unrelated.rs", src)],
        "src/unrelated.rs::test_unrelated",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/unrelated.rs::ChildWorker.work"),
        "p.get_worker().work() must resolve to ChildWorker.work: {targets:?}"
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/unrelated.rs::ChildWorker.common_name"),
        "p.get_worker().common_name() must resolve to ChildWorker.common_name: {targets:?}"
    );
    assert!(
        !targets.iter().any(|t| t == "src/unrelated.rs::ParentService.common_name"),
        "p.get_worker().common_name() must NOT falsely resolve to ParentService.common_name: {targets:?}"
    );
}

#[test]
fn adversarial_non_builder_primitive_negative_test() {
    let src = "\
pub struct MasterServer { port: u16 }
impl MasterServer {
    pub fn new() -> Self { Self { port: 8080 } }
    pub fn get_port(&self) -> u16 { self.port }
    pub fn shutdown(&self) {}
}

pub fn test_primitive_chain() {
    let s = MasterServer::new();
    // In invalid code or partial AST: s.get_port().shutdown()
    // u16 does NOT have shutdown(). MasterServer DOES have shutdown().
    // DevMap must NOT falsely propagate MasterServer as the receiver for shutdown()!
    s.get_port().shutdown();
}
";
    let targets = calls_from(
        &[("src/primitive.rs", src)],
        "src/primitive.rs::test_primitive_chain",
    );
    assert!(
        !targets
            .iter()
            .any(|t| t == "src/primitive.rs::MasterServer.shutdown"),
        "s.get_port().shutdown() must NOT falsely resolve to MasterServer.shutdown: {targets:?}"
    );
}

#[test]
fn adversarial_chain_exceeding_max_chars() {
    let builder_src = "\
pub struct LongNameBuilder;
impl LongNameBuilder {
    pub fn new() -> Self { Self }
    pub fn configuration_step_alpha(self) -> Self { self }
    pub fn configuration_step_beta(self) -> Self { self }
    pub fn configuration_step_gamma(self) -> Self { self }
    pub fn configuration_step_delta(self) -> Self { self }
    pub fn execute(&self) {}
}

pub fn test_long_names() {
    let b = LongNameBuilder::new();
    b.configuration_step_alpha().configuration_step_beta().configuration_step_gamma().configuration_step_delta().execute();
}
";
    let targets = calls_from(
        &[("src/long.rs", builder_src)],
        "src/long.rs::test_long_names",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/long.rs::LongNameBuilder.execute"),
        "long-named chain must resolve execute(): {targets:?}"
    );
}

#[test]
fn adversarial_builder_chain_depth_20() {
    let mut builder_src = String::from(
        "\
pub struct DeepBuilder;
impl DeepBuilder {
    pub fn new() -> Self { Self }
",
    );
    for i in 1..=20 {
        builder_src.push_str(&format!("    pub fn s{i}(self) -> Self {{ self }}\n"));
    }
    builder_src.push_str("    pub fn done(&self) {}\n}\n\npub fn test_depth_20() {\n    let b = DeepBuilder::new();\n    b");
    for i in 1..=20 {
        builder_src.push_str(&format!(".s{i}()"));
    }
    builder_src.push_str(".done();\n}\n");

    let targets = calls_from(
        &[("src/deep20.rs", &builder_src)],
        "src/deep20.rs::test_depth_20",
    );
    assert!(
        targets
            .iter()
            .any(|t| t == "src/deep20.rs::DeepBuilder.done"),
        "chain of depth 20 must resolve to DeepBuilder.done: {targets:?}"
    );
}

#[test]
fn adversarial_typescript_deep_chain_and_shadowing() {
    let ts_src = "\
class SqlBuilder {
    select(f: string): this { return this; }
    from(t: string): this { return this; }
    where(c: string): this { return this; }
    orderBy(col: string): this { return this; }
    limit(n: number): this { return this; }
    build(): string { return ''; }
}

class AltBuilder {
    altAction(): void {}
}

function runSql() {
    const q = new SqlBuilder();
    function inner() {
        const q = new AltBuilder();
        q.altAction();
    }
    inner();
    q.select('*').from('users').where('active').orderBy('id').limit(10).build();
}
";
    let targets = calls_from(&[("src/sql.ts", ts_src)], "src/sql.ts::runSql");
    assert!(
        targets.iter().any(|t| t == "src/sql.ts::SqlBuilder.build"),
        "outer builder must resolve to SqlBuilder.build: {targets:?}"
    );
}

#[test]
fn adversarial_go_method_chain_on_pointer() {
    let go_src = "\
package builder

type Request struct{}

func New() *Request { return &Request{} }
func (r *Request) Header(k, v string) *Request { return r }
func (r *Request) Send() {}

func Make() {
    r := New()
    r.Header(\"a\", \"b\").Send()
}
";
    let targets = calls_from(&[("builder/req.go", go_src)], "builder/req.go::Make");
    eprintln!("Go chained targets: {targets:?}");
    assert!(
        targets.iter().any(|t| t == "builder/req.go::Request.Send"),
        "Go chained pointer method must resolve to Request.Send: {targets:?}"
    );
}

// A TypeScript factory that returns an interface: the interface is the only
// type the value can be called through, so a single indexed `interface` of that
// name types the value exactly as a single indexed class does.

const CTL_FACTORY: &str = "\
export interface Ctl {
  zzstart(): void;
}
export function makeCtl(): Ctl {
  return { zzstart() {} };
}
";

const CTL_CALLER: &str = "\
import { makeCtl } from './ctl';
export function Panel() {
  const c = makeCtl();
  c.zzstart();
}
";

#[test]
fn a_ts_local_built_by_a_factory_returning_a_unique_interface_dispatches_to_its_member() {
    let targets = calls_from(
        &[("src/ctl.ts", CTL_FACTORY), ("src/Panel.ts", CTL_CALLER)],
        "src/Panel.ts::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/ctl.ts::Ctl.zzstart"),
        "got {targets:?}"
    );
}

#[test]
fn a_ts_factory_returning_an_interface_declared_twice_stays_unresolved() {
    let other = "\
export interface Ctl {
  zzstart(): void;
}
";
    let targets = calls_from(
        &[
            ("src/ctl.ts", CTL_FACTORY),
            ("src/other.ts", other),
            ("src/Panel.ts", CTL_CALLER),
        ],
        "src/Panel.ts::Panel",
    );
    assert!(
        !targets.iter().any(|t| t.ends_with("Ctl.zzstart")),
        "two interfaces named Ctl cannot type the value: {targets:?}"
    );
}

#[test]
fn a_ts_factory_returning_a_merged_class_and_interface_name_is_not_widened() {
    // Declaration merging: the name is a class and an interface at once. The
    // interface arm abstains (it needs the interface to be the only type), and
    // the existing class rule still sees two candidates (class + interface is
    // one class), so the class path decides exactly as before.
    let merged = "\
export interface Ctl {
  zzstart(): void;
}
export class Ctl {
  zzstart() {}
}
export function makeCtl(): Ctl {
  return new Ctl();
}
";
    let with_other_interface = "\
export interface Ctl {
  zzstart(): void;
}
";
    let targets = calls_from(
        &[
            ("src/ctl.ts", merged),
            ("src/other.ts", with_other_interface),
            ("src/Panel.ts", CTL_CALLER),
        ],
        "src/Panel.ts::Panel",
    );
    assert!(
        targets.iter().all(|t| t != "src/other.ts::Ctl.zzstart"),
        "the interface arm must not pick the namesake interface: {targets:?}"
    );
}

#[test]
fn a_ts_factory_returning_a_class_still_dispatches_to_its_class() {
    let service = "\
export class Impl {
  zzstart() {}
}
export function makeImpl(): Impl {
  return new Impl();
}
";
    let caller = "\
import { makeImpl } from './impl';
export function Panel() {
  const c = makeImpl();
  c.zzstart();
}
";
    let targets = calls_from(
        &[("src/impl.ts", service), ("src/Panel.ts", caller)],
        "src/Panel.ts::Panel",
    );
    assert!(
        targets.iter().any(|t| t == "src/impl.ts::Impl.zzstart"),
        "got {targets:?}"
    );
}

#[test]
fn a_python_or_go_name_matching_an_interface_is_not_admitted_by_the_ts_rule() {
    // The interface arm is JS/TS only: when Rung 0 abstains (dot-import) and a
    // Go factory reaches `factory_return_type`, a Go interface keeps the
    // behaviour it had before.
    let go_factory = "\
package reg

type Store interface{ Zzput() }

func NewStore() Store { return nil }
";
    let go_caller = "\
package reg

import . \"fmt\"

func Use() {
	s := NewStore()
	s.Zzput()
}
";
    let before = calls_from(
        &[("reg/store.go", go_factory), ("reg/use.go", go_caller)],
        "reg/use.go::Use",
    );
    assert!(
        !before.iter().any(|t| t.ends_with("Store.Zzput")),
        "the interface arm is JS/TS only: {before:?}"
    );
}

#[test]
fn a_cpp_auto_local_from_a_struct_or_smart_pointer_factory_dispatches_to_its_type() {
    let source = "\
struct Lease {
    void zzrenew() {}
};

struct Lease *make_struct_lease() { return nullptr; }
const struct Lease *make_const_lease() { return nullptr; }
std::unique_ptr<Lease> make_unique_lease() { return nullptr; }

void use_struct() {
    auto a = make_struct_lease();
    a->zzrenew();
}

void use_const() {
    auto b = make_const_lease();
    b->zzrenew();
}

void use_unique() {
    auto c = make_unique_lease();
    c->zzrenew();
}
";
    for caller in ["a.cpp::use_struct", "a.cpp::use_const", "a.cpp::use_unique"] {
        let targets = calls_from(&[("a.cpp", source)], caller);
        assert!(
            targets.iter().any(|t| t == "a.cpp::Lease.zzrenew"),
            "{caller}: expected a.cpp::Lease.zzrenew, got {targets:?}"
        );
    }
}

#[test]
fn cpp_stdlib_smart_pointer_factories_resolve_methods_and_constructor_edges() {
    let source = "\
struct Service {
    explicit Service(int id) {}
    void zzrun() {}
};

void use_unique() {
    auto p = std::make_unique<Service>(1);
    p->zzrun();
}

void use_shared() {
    auto q = std::make_shared<Service>(1);
    q->zzrun();
}

void use_unqualified() {
    using namespace std;
    auto r = make_unique<Service>(1);
    r->zzrun();
}
";
    for caller in [
        "a.cpp::use_unique",
        "a.cpp::use_shared",
        "a.cpp::use_unqualified",
    ] {
        let targets = calls_from(&[("a.cpp", source)], caller);
        assert!(
            targets.iter().any(|t| t == "a.cpp::Service.zzrun"),
            "{caller}: expected method edge a.cpp::Service.zzrun, got {targets:?}"
        );
        assert!(
            targets.iter().any(|t| t == "a.cpp::Service"),
            "{caller}: expected constructor edge a.cpp::Service, got {targets:?}"
        );
    }
}

#[test]
fn cpp_in_repo_template_factory_resolves_auto_receiver_methods() {
    let header = "\
struct Service {
    explicit Service(int id) {}
    void zzrun() {}
};

template <typename T>
std::unique_ptr<T> build() {
    return std::make_unique<T>(1);
}

namespace fac {
template <class T>
std::shared_ptr<T> create(int id) {
    return std::make_shared<T>(id);
}
}
";
    let main_src = "\
#include \"service.hpp\"

void use_build() {
    auto p = build<Service>();
    p->zzrun();
}

void use_ns_create() {
    auto q = fac::create<Service>(1);
    q->zzrun();
}
";
    let files = [("service.hpp", header), ("main.cpp", main_src)];
    for caller in ["main.cpp::use_build", "main.cpp::use_ns_create"] {
        let targets = calls_from(&files, caller);
        assert!(
            targets.iter().any(|t| t == "service.hpp::Service.zzrun"),
            "{caller}: expected service.hpp::Service.zzrun, got {targets:?}"
        );
    }
}

#[test]
fn cpp_raii_stack_and_brace_constructors_emit_calls_and_resolve_auto_brace() {
    let source = "\
struct Service {
    explicit Service(int id) {}
    void zzrun() {}
};

void auto_brace() {
    auto s = Service{1};
    s.zzrun();
}

void stack_direct() {
    Service s(1);
    s.zzrun();
}

void stack_brace() {
    Service s{1};
    s.zzrun();
}

Service return_brace() {
    return Service{1};
}

void copy_brace_no_duplicate() {
    Service s = Service{1};
    s.zzrun();
}
";
    for caller in [
        "a.cpp::auto_brace",
        "a.cpp::stack_direct",
        "a.cpp::stack_brace",
        "a.cpp::copy_brace_no_duplicate",
    ] {
        let targets = calls_from(&[("a.cpp", source)], caller);
        assert!(
            targets.iter().any(|t| t == "a.cpp::Service"),
            "{caller}: expected constructor edge a.cpp::Service, got {targets:?}"
        );
        assert!(
            targets.iter().any(|t| t == "a.cpp::Service.zzrun"),
            "{caller}: expected method edge a.cpp::Service.zzrun, got {targets:?}"
        );
    }

    let ret_targets = calls_from(&[("a.cpp", source)], "a.cpp::return_brace");
    assert!(
        ret_targets.iter().any(|t| t == "a.cpp::Service"),
        "return_brace: expected constructor edge a.cpp::Service, got {ret_targets:?}"
    );

    let ext = devmap_extract::extract_file("a.cpp", source);
    let copy_ctor_calls = ext
        .calls
        .iter()
        .filter(|c| {
            c.caller_symbol.as_deref() == Some("a.cpp::copy_brace_no_duplicate")
                && c.callee_name == "Service"
        })
        .count();
    assert_eq!(
        copy_ctor_calls, 1,
        "Service s = Service{{1}} must emit exactly one constructor call, got {copy_ctor_calls}"
    );
}

#[test]
fn cpp_template_and_stack_constructor_guardrails_abstain_cleanly() {
    let source = "\
struct Service {
    explicit Service(int id) {}
    void zzrun() {}
};

template <typename... Ts>
std::unique_ptr<Service> variadic_factory() { return nullptr; }

template <int N, typename T>
std::unique_ptr<T> nontype_param_factory() { return nullptr; }

template <>
std::unique_ptr<Service> specialized_factory<Service>() { return nullptr; }

void refused_constructions() {
    int a(1);
    int b{2};
    auto c = int{3};
    Service arr[2] = {};
    Service* ptr(nullptr);
    Service proto(int);
    Service vexing();
    struct { int x; } anon{1};
}

void refused_template_calls() {
    auto x = nontype_param_factory<42, Service>();
    x->zzrun();
}
";
    let ext = devmap_extract::extract_file("a.cpp", source);
    assert!(
        ext.cpp_template_fn_facts.is_empty(),
        "variadic, non-type, and specialized templates must abstain, got {:?}",
        ext.cpp_template_fn_facts
    );
    assert!(
        ext.cpp_call_type_args.is_empty(),
        "calls with non-type template args must abstain, got {:?}",
        ext.cpp_call_type_args
    );
    let refused_calls: Vec<_> = ext
        .calls
        .iter()
        .filter(|c| c.caller_symbol.as_deref() == Some("a.cpp::refused_constructions"))
        .collect();
    assert!(
        refused_calls.is_empty(),
        "primitives, arrays, pointers, prototypes, and anonymous structs must emit no constructor calls, got {refused_calls:?}"
    );

    let targets = calls_from(&[("a.cpp", source)], "a.cpp::refused_template_calls");
    assert!(
        !targets.iter().any(|t| t == "a.cpp::Service.zzrun"),
        "non-type template call must not guess Service.zzrun, got {targets:?}"
    );

    // Non-C++ files must omit the new fields from serialized JSON (zero payload growth).
    let py_ext = devmap_extract::extract_file("a.py", "def f():\n    return 1\n");
    let py_json = serde_json::to_string(&py_ext).expect("serialize python extraction");
    assert!(
        !py_json.contains("cpp_template_fn_facts") && !py_json.contains("cpp_call_type_args"),
        "non-C++ payloads must omit C++ template fields"
    );
}

#[test]
fn cpp_template_facts_participate_in_deterministic_resolver_fingerprints() {
    let base_src = "\
struct Service { void zzrun() {} };
template <typename T> std::unique_ptr<T> build() { return std::make_unique<T>(); }
void f() { auto p = build<Service>(); p->zzrun(); }
";
    let changed_src = "\
struct Service { void zzrun() {} };
struct Other { void zzrun() {} };
template <typename T> std::unique_ptr<T> build() { return std::make_unique<T>(); }
void f() { auto p = build<Other>(); p->zzrun(); }
";
    let ext1 = devmap_extract::extract_file("a.cpp", base_src);
    let ext2 = devmap_extract::extract_file("a.cpp", changed_src);

    let mut r1 = Resolver::new();
    r1.index_extractions(std::slice::from_ref(&ext1));
    let res1_a = r1
        .resolve_all_with_limits_reusing(
            std::slice::from_ref(&ext1),
            devmap_resolve::ResolutionLimits::default(),
            std::collections::BTreeMap::new(),
        )
        .expect("resolve 1a");

    let mut r1_repeat = Resolver::new();
    r1_repeat.index_extractions(std::slice::from_ref(&ext1));
    let res1_b = r1_repeat
        .resolve_all_with_limits_reusing(
            std::slice::from_ref(&ext1),
            devmap_resolve::ResolutionLimits::default(),
            std::collections::BTreeMap::new(),
        )
        .expect("resolve 1b");
    assert_eq!(
        res1_a.produced["a.cpp"].index_deps, res1_b.produced["a.cpp"].index_deps,
        "per-file dependency fingerprints must be deterministic"
    );

    let mut r2 = Resolver::new();
    r2.index_extractions(std::slice::from_ref(&ext2));
    let res2 = r2
        .resolve_all_with_limits_reusing(
            std::slice::from_ref(&ext2),
            devmap_resolve::ResolutionLimits::default(),
            std::collections::BTreeMap::new(),
        )
        .expect("resolve 2");
    assert_ne!(
        res1_a.produced["a.cpp"].index_deps, res2.produced["a.cpp"].index_deps,
        "changing C++ call-site template args must change per-file dependency fingerprints"
    );
}

#[test]
fn ts_multi_step_fluent_factory_chains_resolve_dotted_roots_and_generic_nominal_returns() {
    let schemas = "\
export class ZodType {
  nullable(): ZodNullable<this> { return new ZodNullable(); }
  refine(fn: unknown): this { return this; }
  superRefine(fn: unknown): this { return this; }
}
export class ZodNullable<T> extends ZodType {}
export class ZodString extends ZodType {
  min(n: number): this { return this; }
  max(n: number): this { return this; }
  regex(re: RegExp): this { return this; }
}
export class ZodObject<T> extends ZodType {}
export class ZodFunction<I, O> extends ZodType {
  input(args: unknown): ZodFunction<I, O> { return this; }
  output(ret: unknown): ZodFunction<I, O> { return this; }
}
export function string(): ZodString { return new ZodString(); }
export function object<T>(shape: T): ZodObject<T> { return new ZodObject(); }
export function fnFactory<I, O>(): ZodFunction<I, O> { return new ZodFunction(); }
export function unindexedStep(): UnknownType { return {} as any; }
export function asyncString(): Promise<ZodString> { return Promise.resolve(new ZodString()); }
";
    let core_index = "export * from './schemas.js';\n";
    let barrel = "\
export * from './schemas.js';\n\
export * as core from './core_index.js';\n";
    let caller = "\
import * as z from './barrel';
export function runBasic() {
  z.string().min(1).max(5).regex(/^[a-z]+$/);
}
export function runDotted() {
  z.core.string().min(1).max(5).regex(/^[0-9]+$/);
}
export function runObjectChain() {
  z.object({ a: z.string() }).nullable().refine(() => true).superRefine(() => {});
}
export function runLocalChain() {
  const chained = z.object({ a: z.string() }).nullable().refine(() => true);
  chained.superRefine(() => {});
}
export function runFunctionChain() {
  z.fnFactory().input([]).output({});
}
export function mustAbstain() {
  z.unindexedStep().min(1).regex(/x/);
  z.asyncString().regex(/x/);
}
";
    let files = [
        ("src/schemas.ts", schemas),
        ("src/core_index.ts", core_index),
        ("src/barrel.ts", barrel),
        ("src/caller.ts", caller),
    ];

    for (caller_sym, expected) in [
        ("src/caller.ts::runBasic", "src/schemas.ts::ZodString.regex"),
        (
            "src/caller.ts::runDotted",
            "src/schemas.ts::ZodString.regex",
        ),
        (
            "src/caller.ts::runObjectChain",
            "src/schemas.ts::ZodType.superRefine",
        ),
        (
            "src/caller.ts::runLocalChain",
            "src/schemas.ts::ZodType.superRefine",
        ),
        (
            "src/caller.ts::runFunctionChain",
            "src/schemas.ts::ZodFunction.output",
        ),
    ] {
        let targets = calls_from(&files, caller_sym);
        assert!(
            targets.iter().any(|t| t == expected),
            "{caller_sym}: expected {expected}, got {targets:?}"
        );
    }

    let abstained = calls_from(&files, "src/caller.ts::mustAbstain");
    assert!(
        !abstained
            .iter()
            .any(|t| t == "src/schemas.ts::ZodString.regex"),
        "unindexed intermediate or unawaited Promise<ZodString> must abstain: {abstained:?}"
    );
}
