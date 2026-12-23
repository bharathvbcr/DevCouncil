//! Swift resolver-side residue (ft-915b0a03): a private nested namesake, a
//! protocol-extension method chained after another call, a closure stored in a
//! property and called through it, and a nested type named from outside its
//! type. Each positive case has the adversarial neighbour that must abstain.

use devmap_extract::extract_file;
use devmap_extract::model::{EdgeKind, Extraction};
use devmap_resolve::model::{ResolutionResult, ResolvedEdge, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve(files: &[(&str, &str)]) -> ResolutionResult {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let result = resolver.resolve_all(&extractions).unwrap();
    let dangling = resolver.dangling_targets(&result);
    assert!(dangling.is_empty(), "dangling: {dangling:?}");
    result
}

/// Every use edge (call or reference) whose source ends with `caller`.
fn uses(result: &ResolutionResult, caller: &str) -> Vec<String> {
    let mut out: Vec<String> = result
        .edges
        .iter()
        .filter(|e: &&ResolvedEdge| {
            matches!(e.edge_kind, EdgeKind::References | EdgeKind::Calls)
                && (e.source_symbol.ends_with(&format!("::{caller}"))
                    || e.source_symbol.ends_with(&format!(".{caller}")))
        })
        .map(|e| e.target_symbol.clone())
        .collect();
    out.sort();
    out
}

fn has(u: &[String], target: &str) -> bool {
    u.iter().any(|t| t.ends_with(target))
}

// ------------------------------------------------- T7: private nested namesake

const RNG: &str = "struct Rng {\n var seed: Int\n mutating func next() -> Int { seed += 1; return seed }\n}\nfunc roll() -> Int {\n var r = Rng(seed: 1)\n return r.next()\n}\n";
const PRIVATE_RNG: &str =
    "struct Wrapper {\n private struct Rng {\n  func next() -> Int { 0 }\n }\n func inner() -> Int { Rng().next() }\n}\n";

#[test]
fn a_private_nested_namesake_in_another_file_does_not_hide_the_visible_type() {
    let r = resolve(&[
        ("Sources/M/Q6.swift", RNG),
        ("Sources/M/Q7.swift", PRIVATE_RNG),
    ]);
    let u = uses(&r, "roll");
    assert!(has(&u, "Q6.swift::Rng.next"), "{u:?}");
    assert!(!has(&u, "Q7.swift::Rng.next"), "{u:?}");
}

#[test]
fn a_private_nested_type_alone_in_another_file_is_not_the_receivers_type() {
    let caller = "func roll() -> Int {\n var r = Rng()\n return r.next()\n}\n";
    let r = resolve(&[
        ("Sources/M/Q7.swift", PRIVATE_RNG),
        ("Sources/M/Q8.swift", caller),
    ]);
    let u = uses(&r, "roll");
    assert!(!has(&u, "Rng.next"), "{u:?}");
}

#[test]
fn two_visible_namesakes_still_abstain() {
    let other = "struct Rng {\n func next() -> Int { 0 }\n}\n";
    let r = resolve(&[("Sources/M/Q6.swift", RNG), ("Sources/M/Q9.swift", other)]);
    let u = uses(&r, "roll");
    assert!(!has(&u, "Rng.next"), "{u:?}");
}

#[test]
fn a_fileprivate_member_of_another_file_is_not_a_candidate() {
    let hidden = "extension Rng {\n fileprivate func next() -> Int { 0 }\n}\n";
    let r = resolve(&[("Sources/M/Q6.swift", RNG), ("Sources/M/Q9.swift", hidden)]);
    let u = uses(&r, "roll");
    assert!(has(&u, "Q6.swift::Rng.next"), "{u:?}");
    assert!(!has(&u, "Q9.swift::Rng.next"), "{u:?}");
}

// ------------------------------------------ O3: a chain through a return type

const VIEW: &str = "protocol View {}\nextension View {\n func padding() -> some View { self }\n func badge() -> some View { self }\n}\nstruct Other { func badge() {} }\nstruct Base: View {}\nstruct Screen: View {\n var base: Base\n func body() { base.padding().badge() }\n}\n";

#[test]
fn a_protocol_extension_method_chained_after_another_is_the_protocols() {
    let r = resolve(&[("Sources/M/Q3.swift", VIEW)]);
    let u = uses(&r, "Screen.body");
    assert!(has(&u, "View.padding"), "{u:?}");
    assert!(has(&u, "View.badge"), "{u:?}");
    assert!(!has(&u, "Other.badge"), "{u:?}");
}

#[test]
fn a_chain_through_a_written_concrete_return_type_binds_the_next_call() {
    let src = "struct Cmd { func inverse() {} }\nstruct Hist { func top() -> Cmd { Cmd() } }\nstruct Runner {\n var hist: Hist\n func go() { hist.top().inverse() }\n}\nstruct Decoy { func inverse() {} }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "Runner.go");
    assert!(has(&u, "Cmd.inverse"), "{u:?}");
    assert!(!has(&u, "Decoy.inverse"), "{u:?}");
}

#[test]
fn a_chain_through_an_overload_set_types_nothing() {
    let src = "struct Cmd { func inverse() {} }\nstruct Other { func inverse() {} }\nstruct Hist {\n func top() -> Cmd { Cmd() }\n func top(_ n: Int) -> Other { Other() }\n}\nstruct Runner {\n var hist: Hist\n func go() { hist.top().inverse() }\n}\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "Runner.go");
    assert!(!has(&u, "inverse"), "{u:?}");
}

#[test]
fn a_chain_through_an_optional_or_collection_result_types_nothing() {
    let src = "struct Cmd { func inverse() {} }\nstruct Hist {\n func top() -> Cmd? { nil }\n func all() -> [Cmd] { [] }\n}\nstruct Runner {\n var hist: Hist\n func go() { hist.top().inverse(); hist.all().inverse() }\n}\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "Runner.go");
    assert!(!has(&u, "Cmd.inverse"), "{u:?}");
}

#[test]
fn a_chain_whose_result_type_is_declared_twice_types_nothing() {
    let a = "struct Cmd { func inverse() {} }\nstruct Hist { func top() -> Cmd { Cmd() } }\nstruct Runner {\n var hist: Hist\n func go() { hist.top().inverse() }\n}\n";
    let b = "struct Cmd { func inverse() {} }\n";
    let r = resolve(&[("Sources/M/A.swift", a), ("Sources/M/B.swift", b)]);
    let u = uses(&r, "Runner.go");
    assert!(!has(&u, "Cmd.inverse"), "{u:?}");
}

#[test]
fn a_chain_on_an_untyped_root_types_nothing() {
    let src = "struct Cmd { func inverse() {} }\nstruct Hist { func top() -> Cmd { Cmd() } }\nfunc go(_ mystery: Foo) { mystery.top().inverse() }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "go");
    assert!(!has(&u, "Cmd.inverse"), "{u:?}");
}

// --------------------------------------- a closure stored in a property, called

#[test]
#[ignore = "needs extractor function-type facts (schema frozen at 97), ft-915b0a03 follow-up"]
fn a_closure_property_called_through_its_name_is_a_use_of_the_property() {
    let src = "struct S { var handler: () -> Void }\nstruct T { var handler: () -> Void }\nfunc g(_ s: S) { s.handler() }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "g");
    assert!(has(&u, "S.handler"), "{u:?}");
    assert!(!has(&u, "T.handler"), "{u:?}");
}

#[test]
fn a_method_of_the_name_wins_over_a_property_call() {
    let src = "struct S {\n var size: Int\n func size(_ n: Int) -> Int { n }\n}\nfunc g(_ s: S) -> Int { s.size(1) }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "g");
    assert!(has(&u, "S.size"), "{u:?}");
}

#[test]
fn a_closure_property_call_on_an_unknown_receiver_binds_nothing() {
    let src = "struct S { var handler: () -> Void }\nfunc g(_ s: Mystery) { s.handler() }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "g");
    assert!(!has(&u, "S.handler"), "{u:?}");
}

#[test]
#[ignore = "needs extractor function-type facts (schema frozen at 97), ft-915b0a03 follow-up"]
fn a_closure_property_inherited_from_a_protocol_requirement_is_reached() {
    let src = "protocol P { var handler: () -> Void { get } }\nfunc g(_ p: P) { p.handler() }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    let u = uses(&r, "g");
    assert!(has(&u, "P.handler"), "{u:?}");
}

// ------------------------------ honest rows the extractor's output cannot lift
//
// sw.O1c, sw.T4 and sw.Y1 stay in known_failing.tsv because the resolver is
// handed too little (see the notes there). What it must do meanwhile is stay
// silent: no edge to a decoy of the same member name.

#[test]
fn honest_row_a_local_typed_by_a_free_function_returning_a_collection_binds_no_decoy() {
    let src = "struct Parcel { func weight() -> Int { 1 } }\nstruct Decoy { func weight() -> Int { 2 } }\nfunc loadItems() -> [Parcel] { [] }\nstruct Crate {\n func fromFree() { let xs = loadItems(); _ = xs.map { $0.weight() } }\n}\n";
    let r = resolve(&[("Sources/M/Q1.swift", src)]);
    let u = uses(&r, "Crate.fromFree");
    assert!(!has(&u, "Decoy.weight"), "{u:?}");
}

#[test]
fn honest_row_a_member_initialised_from_a_shared_singleton_binds_no_decoy() {
    let src = "struct Mgr { static let shared = Mgr(); func run() {} }\nstruct Decoy { func run() {} }\nfinal class Runner {\n private let m = Mgr.shared\n func t4() { m.run() }\n}\n";
    let r = resolve(&[("Sources/M/Q5.swift", src)]);
    let u = uses(&r, "Runner.t4");
    assert!(!has(&u, "Decoy.run"), "{u:?}");
}

#[test]
fn honest_row_a_shadowed_singleton_binds_the_local_not_the_type() {
    let src = "struct Mgr { static let shared = Mgr(); func run() {} }\nstruct Other { func run() {} }\nfinal class Runner {\n private let m = Mgr.shared\n func t() { let m = Other(); m.run() }\n}\n";
    let r = resolve(&[("Sources/M/Q5.swift", src)]);
    let u = uses(&r, "Runner.t");
    assert!(has(&u, "Other.run"), "{u:?}");
    assert!(!has(&u, "Mgr.run"), "{u:?}");
}

#[test]
fn honest_row_a_cross_file_extension_typealias_never_binds_the_top_level_type() {
    let depot = "struct Lot { func mass() -> Int { 1 } }\nstruct Stock { func mass() -> Int { 2 } }\nstruct Depot {\n var lots: [Stock]\n func tally() { lots.forEach { _ = $0.mass() } }\n}\n";
    let ext = "extension Depot { typealias Stock = Lot }\n";
    let r = resolve(&[("Sources/M/Q9.swift", depot), ("Sources/M/Q10.swift", ext)]);
    let u = uses(&r, "Depot.tally");
    assert!(!has(&u, "Stock.mass"), "{u:?}");
}

#[test]
fn two_modules_declaring_one_nested_type_name_bind_neither_from_outside() {
    let a = "struct A { struct Item { func weigh() {} } }\n";
    let b = "struct B { struct Item { func weigh() {} } }\n";
    let caller = "func go() { let i = Item(); i.weigh() }\n";
    let r = resolve(&[
        ("Sources/One/A.swift", a),
        ("Sources/Two/B.swift", b),
        ("Sources/Three/C.swift", caller),
    ]);
    let u = uses(&r, "go");
    assert!(!has(&u, "Item.weigh") && !has(&u, "Item"), "{u:?}");
}

// ------------------------- X42: deinit and extension members of another file

#[test]
fn a_deinit_body_reaches_an_extension_member_declared_in_another_file() {
    let class = "final class Session {\n deinit {\n  cleanup()\n  self.drain()\n }\n}\nclass Other { func cleanup() {}\n func drain() {} }\n";
    let ext = "extension Session {\n func cleanup() {}\n func drain() {}\n}\n";
    let r = resolve(&[
        ("Sources/M/Session.swift", class),
        ("Sources/M/SessionExt.swift", ext),
    ]);
    let u = uses(&r, "Session");
    assert!(has(&u, "SessionExt.swift::Session.cleanup"), "{u:?}");
    assert!(has(&u, "SessionExt.swift::Session.drain"), "{u:?}");
    assert!(
        !has(&u, "Other.cleanup") && !has(&u, "Other.drain"),
        "{u:?}"
    );
}

// ------------------------------------------- a nested type is named from inside

const OUTER: &str = "struct A {\n struct Inner {}\n func f() { _ = Inner() }\n}\n";

#[test]
fn a_nested_type_does_not_leak_into_an_unrelated_type_or_function() {
    let other = "struct B { func g() { _ = Inner() } }\nfunc free() { _ = Inner() }\n";
    let r = resolve(&[("Sources/M/A.swift", OUTER), ("Sources/M/B.swift", other)]);
    assert!(
        has(&uses(&r, "f"), "A.Inner"),
        "control: the outer type still binds"
    );
    assert!(!has(&uses(&r, "B.g"), "A.Inner"), "{:?}", uses(&r, "B.g"));
    assert!(!has(&uses(&r, "free"), "A.Inner"), "{:?}", uses(&r, "free"));
}

#[test]
fn a_nested_type_is_still_named_from_an_extension_in_another_file() {
    let ext = "extension A { func h() { _ = Inner() } }\n";
    let r = resolve(&[("Sources/M/A.swift", OUTER), ("Sources/M/E.swift", ext)]);
    assert!(has(&uses(&r, "A.h"), "A.Inner"), "{:?}", uses(&r, "A.h"));
}

#[test]
fn a_nested_type_is_still_named_from_a_sibling_nested_type_and_a_subclass() {
    let src = "class A {\n class Inner {}\n class Other { func k() { _ = Inner() } }\n}\nclass Sub: A { func m() { _ = Inner() } }\n";
    let r = resolve(&[("Sources/M/A.swift", src)]);
    assert!(
        has(&uses(&r, "Sub.m"), "A.Inner"),
        "{:?}",
        uses(&r, "Sub.m")
    );
    assert!(has(&uses(&r, "k"), "A.Inner"), "{:?}", uses(&r, "k"));
}

#[test]
fn a_typealias_naming_the_nested_type_keeps_the_binding() {
    let alias = "typealias Inner = A.Inner\nfunc free() { _ = Inner() }\n";
    let r = resolve(&[("Sources/M/A.swift", OUTER), ("Sources/M/B.swift", alias)]);
    assert!(has(&uses(&r, "free"), "A.Inner"), "{:?}", uses(&r, "free"));
}

#[test]
fn swift_extension_typealias_resolves_member_call() {
    let model = "struct Payload {\n    func encode() {}\n}\n";
    let ext = "struct Envelope {}\nextension Envelope {\n    typealias Item = Payload\n    func send(_ item: Item) {\n        item.encode()\n    }\n}\n";
    let r = resolve(&[
        ("Sources/M/Payload.swift", model),
        ("Sources/M/Envelope.swift", ext),
    ]);
    assert!(
        has(&uses(&r, "Envelope.send"), "Payload.encode"),
        "{:?}",
        uses(&r, "Envelope.send")
    );
}

#[test]
fn swift_static_property_assigned_to_local_types_member_call() {
    let mgr = "final class Mgr {\n    static let shared = Mgr()\n    func sync() {}\n}\n";
    let caller = "final class Screen {\n    private let m = Mgr.shared\n    func refresh() {\n        m.sync()\n    }\n}\n";
    let r = resolve(&[
        ("Sources/M/Mgr.swift", mgr),
        ("Sources/M/Screen.swift", caller),
    ]);
    assert!(
        has(&uses(&r, "Screen.refresh"), "Mgr.sync"),
        "{:?}",
        uses(&r, "Screen.refresh")
    );
}

#[test]
fn swift_closure_element_from_cross_file_array_return_types_dollar_zero() {
    let item =
        "struct Entry {\n    func score() -> Int { 1 }\n}\nfunc loadEntries() -> [Entry] { [] }\n";
    let caller = "func total() -> [Int] {\n    loadEntries().map { $0.score() }\n}\n";
    let r = resolve(&[
        ("Sources/M/Entry.swift", item),
        ("Sources/M/Total.swift", caller),
    ]);
    assert!(
        has(&uses(&r, "total"), "Entry.score"),
        "{:?}",
        uses(&r, "total")
    );
}

#[test]
fn swift_unique_global_guards_block_unrelated_type_method_and_unimported_module() {
    let owner = "struct Owner {\n    func secretMethodOnlyOnOwner() {}\n}\n";
    let unrelated =
        "struct Unrelated {\n    func run() {\n        secretMethodOnlyOnOwner()\n    }\n}\n";
    let r1 = resolve(&[
        ("Sources/M/Owner.swift", owner),
        ("Sources/M/Unrelated.swift", unrelated),
    ]);
    assert!(
        !has(&uses(&r1, "Unrelated.run"), "Owner.secretMethodOnlyOnOwner"),
        "unrelated type must not bind bare call to another type's method: {:?}",
        uses(&r1, "Unrelated.run")
    );

    let mod_a = "public func onlyInModA() {}\n";
    let mod_b = "func callWithoutImport() {\n    onlyInModA()\n}\n";
    let r2 = resolve(&[
        ("Sources/ModA/A.swift", mod_a),
        ("Sources/ModB/B.swift", mod_b),
    ]);
    assert!(
        !has(&uses(&r2, "callWithoutImport"), "onlyInModA"),
        "unimported module function must abstain: {:?}",
        uses(&r2, "callWithoutImport")
    );
}

// --------------------------------------- an SDK type and a namesake elsewhere

/// How each reference to `name` in `file` that bound to nothing is classed.
fn classes(result: &ResolutionResult, file: &str, name: &str) -> Vec<UnresolvedClass> {
    result
        .unresolved
        .iter()
        .filter(|row| row.source_file == file && row.callee_name == name)
        .map(|row| row.class.clone())
        .collect()
}

#[test]
fn an_sdk_type_is_external_unless_the_file_can_name_a_repository_namesake() {
    const SCREEN: &str =
        "import SwiftUI\nstruct Screen: View {\n var body: some View { Text(\"x\") }\n}\n";
    const NAMESAKES: &str = "struct Kit {}\nstruct Outer { protocol View {} }\n";
    let app = "app/Sources/App/Screen.swift";
    let sdk = UnresolvedClass::External {
        module: "SwiftUI".to_string(),
    };

    let elsewhere = resolve(&[
        (app, SCREEN),
        ("kit/Sources/Kit/View.swift", "protocol View {}\n"),
    ]);
    let found = classes(&elsewhere, app, "View");
    assert!(!found.is_empty(), "{:?}", elsewhere.unresolved);
    assert!(found.iter().all(|class| *class == sdk), "{found:?}");

    // The same namesake in the file's own module, or in one it imports, is a
    // reason not to answer for the SDK.
    let imported = format!("import Kit\n{SCREEN}");
    for (what, files) in [
        (
            "own module",
            [(app, SCREEN), ("app/Sources/App/View.swift", NAMESAKES)],
        ),
        (
            "imported",
            [
                (app, imported.as_str()),
                ("kit/Sources/Kit/View.swift", NAMESAKES),
            ],
        ),
    ] {
        let result = resolve(&files);
        let found = classes(&result, app, "View");
        assert!(!found.contains(&sdk), "{what}: {found:?}");
    }
}

// ------------------------------------------- methods on arrays and type members

const COMMANDS: &str = "protocol Cmd { func one() }\nstruct Name {}\n\
extension BidirectionalCollection where Element == Cmd.Type {\n func helpNames() -> [Name] { [] }\n func contains(_ n: Name) -> Bool { false }\n}\n\
extension Array { func twice() {} }\nextension Sequence { func twice() {} }\n";

#[test]
fn an_array_receiver_reaches_the_one_extension_that_declares_the_method() {
    let r = resolve(&[
        ("a.swift", COMMANDS),
        (
            "b.swift",
            "struct Help: Cmd { func one() {} }\nstruct P {\n\
             func param(_ cs: [Cmd.Type]) { _ = cs.helpNames() }\n\
             func literal() { _ = [Help.self].helpNames() }\n\
             func dict(_ cs: [String: Cmd]) { cs.helpNames() }\n\
             func std(_ cs: [Cmd.Type], _ n: Name) { _ = cs.contains(n) }\n\
             func two(_ cs: [Cmd]) { cs.twice() }\n\
             func element(_ cs: [Cmd]) { cs.one() }\n}\n",
        ),
    ]);
    for caller in ["param", "literal"] {
        let u = uses(&r, caller);
        assert!(
            has(&u, "BidirectionalCollection.helpNames"),
            "{caller}: {u:?}"
        );
    }
    // A dictionary is no array, `contains` is the standard library's, two
    // extensions declare `twice`, and an array is not its element.
    for (caller, member) in [
        ("dict", ".helpNames"),
        ("std", ".contains"),
        ("two", ".twice"),
        ("element", ".one"),
    ] {
        let u = uses(&r, caller);
        assert!(!has(&u, member), "{caller}: {u:?}");
    }
}

#[test]
fn a_static_member_of_another_files_type_types_its_receiver() {
    let lock = "class Mutex<T> {\n init(_ v: T) {}\n func withLock() {}\n}\nclass Other { func withLock() {} }\n";
    let shell = "struct Shell {\n static let requesting = Mutex<Int?>(nil)\n static let count: Int = 0\n}\n";
    let use_ = "struct P {\n func run() { Shell.requesting.withLock() }\n func none() { Shell.count.withLock() }\n}\n";
    let r = resolve(&[("l.swift", lock), ("s.swift", shell), ("u.swift", use_)]);
    let u = uses(&r, "run");
    assert!(
        has(&u, "Mutex.withLock") && !has(&u, "Other.withLock"),
        "{u:?}"
    );
    assert!(!has(&uses(&r, "none"), ".withLock"));

    // Two `Shell`s: which one is meant is not known.
    let r = resolve(&[
        ("l.swift", lock),
        ("s.swift", shell),
        (
            "t.swift",
            "struct Shell { static let requesting = Other() }\n",
        ),
        ("u.swift", use_),
    ]);
    assert!(!has(&uses(&r, "run"), ".withLock"));
}
