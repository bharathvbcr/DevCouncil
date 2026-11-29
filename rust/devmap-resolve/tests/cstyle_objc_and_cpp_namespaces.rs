//! Sub-card 6 resolver tests:
//! 1. Objective-C bare C calls inside `@implementation` holding both a C
//!    function `bar` and an ObjC method `- (int)bar` bind the C function (never
//!    the ObjC method), while `[self bar]` binds the ObjC method `T.-bar`.
//! 2. Objective-C++ `.mm` files keep implicit-`this` C++ method calls inside
//!    `struct W` while excluding ObjC methods from bare calls.
//! 3. C++ namespaced types (`namespace a { class S { void m(); }; }`) bind
//!    typed receivers (`S s; s.m()`), qualified calls (`S::m()`), and heritage
//!    (`class Derived : public Base`) cleanly after `file::a.S` disambiguation.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::ResolutionResult;
use devmap_resolve::Resolver;

fn resolve(all: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = all
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn call_pairs(result: &ResolutionResult, from_file: &str) -> Vec<(String, String)> {
    result
        .edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::Calls && e.source_file == from_file)
        .map(|e| (e.source_symbol.clone(), e.target_symbol.clone()))
        .collect()
}

#[test]
fn objc_bare_call_inside_implementation_binds_c_function_not_method() {
    let src = "\
@implementation T
int bar(void) { return 1; }
- (int)bar { return bar(); }
- (int)x { return bar(); }
- (int)y { return [self bar]; }
@end
";
    let result = resolve(&[("o/T.m", src)]);
    let calls = call_pairs(&result, "o/T.m");

    assert!(
        calls
            .iter()
            .any(|(s, t)| s == "o/T.m::T.-x" && t == "o/T.m::bar"),
        "bare bar() inside -x must bind C function o/T.m::bar: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(s, t)| s == "o/T.m::T.-x" && t == "o/T.m::T.-bar"),
        "bare bar() inside -x must not bind ObjC method T.-bar: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, t)| s == "o/T.m::T.-bar" && t == "o/T.m::bar"),
        "bare bar() inside -bar must bind C function o/T.m::bar (not self): {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(s, t)| s == "o/T.m::T.-bar" && t == "o/T.m::T.-bar"),
        "bare bar() inside -bar must not self-bind T.-bar: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, t)| s == "o/T.m::T.-y" && t == "o/T.m::T.-bar"),
        "[self bar] inside -y must bind ObjC method T.-bar: {calls:?}"
    );
}

#[test]
fn objcpp_mm_excludes_objc_methods_on_bare_call_but_keeps_cpp_struct_methods() {
    let src = "\
@implementation T
struct W {
  int g() { return 1; }
};
int W::f() { return g(); }
int bar(void) { return 2; }
- (int)bar { return 3; }
- (int)x { return bar(); }
@end
";
    let result = resolve(&[("o/T.mm", src)]);
    let calls = call_pairs(&result, "o/T.mm");

    assert!(
        calls
            .iter()
            .any(|(s, t)| s == "o/T.mm::T.-x" && t == "o/T.mm::bar"),
        ".mm bare bar() inside -x must bind C fn o/T.mm::bar: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(s, t)| s == "o/T.mm::T.-x" && t == "o/T.mm::T.-bar"),
        ".mm bare bar() inside -x must not bind ObjC method T.-bar: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(s, t)| s == "o/T.mm::W.f" && t == "o/T.mm::W.g"),
        ".mm bare g() inside C++ struct W::f must bind W.g: {calls:?}"
    );
}

#[test]
fn cpp_namespaced_types_resolve_receiver_static_and_heritage_calls() {
    let header = "\
namespace a {
class Base {
public:
  int ping() { return 1; }
};
class Derived : public Base {
public:
  int run() { return this->ping(); }
  static int create() { return 2; }
};
}
";
    let caller = "\
#include \"s.hpp\"
int use_it(Derived d) {
  int x = d.run();
  int y = Derived::create();
  return x + y;
}
";
    let result = resolve(&[("cpp/s.hpp", header), ("cpp/use.cpp", caller)]);

    let header_calls = call_pairs(&result, "cpp/s.hpp");
    assert!(
        header_calls
            .iter()
            .any(|(s, t)| s == "cpp/s.hpp::a.Derived.run" && t == "cpp/s.hpp::a.Base.ping"),
        "inherited this->ping() on namespaced Derived must bind a.Base.ping: {header_calls:?}"
    );

    let caller_calls = call_pairs(&result, "cpp/use.cpp");
    assert!(
        caller_calls
            .iter()
            .any(|(s, t)| s == "cpp/use.cpp::use_it" && t == "cpp/s.hpp::a.Derived.run"),
        "d.run() on namespaced Derived must bind a.Derived.run: {caller_calls:?}"
    );
    assert!(
        caller_calls
            .iter()
            .any(|(s, t)| s == "cpp/use.cpp::use_it" && t == "cpp/s.hpp::a.Derived.create"),
        "Derived::create() on namespaced Derived must bind a.Derived.create: {caller_calls:?}"
    );
}
