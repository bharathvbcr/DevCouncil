//! Regression tests for guarding `name_is_shadowed_by_local` on an absent
//! member receiver (`receiver_expr.is_none()`).
//!
//! Qualified member reads and writes (`vm.state`, `self.count = count`,
//! `this.count = count`, `c.Count = Count`) must still emit `ReferenceKind::Name`
//! references with `receiver_expr.is_some()` even when a local variable or
//! parameter in the enclosing scope shares the member name, while bare local
//! references remain shadowed and method calls do not emit duplicate `Name`
//! references.

use devmap_extract::extract_file;
use devmap_extract::model::{AccessMode, ExtractedReference, ReferenceKind};

fn name_refs<'a>(
    extraction: &'a devmap_extract::model::Extraction,
    name: &str,
) -> Vec<&'a ExtractedReference> {
    extraction
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Name && r.name == name)
        .collect()
}

#[test]
fn shadowed_member_reads_emit_qualified_name_references_across_five_languages() {
    let cases = [
        (
            "Screens.kt",
            concat!(
                "class MainViewModel { val state: String = \"\" }\n",
                "fun HomeScreen(vm: MainViewModel) {\n",
                "    val state = vm.state\n",
                "    println(state)\n",
                "}\n",
            ),
            "state",
            "vm",
        ),
        (
            "lib.rs",
            concat!(
                "pub struct Cfg { pub count: usize }\n",
                "pub fn read(cfg: &Cfg) -> usize {\n",
                "    let count = cfg.count;\n",
                "    count\n",
                "}\n",
            ),
            "count",
            "cfg",
        ),
        (
            "cfg.go",
            concat!(
                "package p\n",
                "type Cfg struct { Count int }\n",
                "func Read(c *Cfg) int {\n",
                "    Count := c.Count\n",
                "    return Count\n",
                "}\n",
            ),
            "Count",
            "c",
        ),
        (
            "cfg.ts",
            concat!(
                "export class Cfg { count = 0; }\n",
                "export function read(cfg: Cfg): number {\n",
                "    const count = cfg.count;\n",
                "    return count;\n",
                "}\n",
            ),
            "count",
            "cfg",
        ),
        (
            "cfg.py",
            concat!(
                "class Cfg:\n",
                "    count: int = 0\n",
                "def read(cfg: Cfg) -> int:\n",
                "    count = cfg.count\n",
                "    return count\n",
            ),
            "count",
            "cfg",
        ),
    ];

    for (path, source, member, expected_receiver) in cases {
        let extraction = extract_file(path, source);
        let refs = name_refs(&extraction, member);
        let qualified: Vec<_> = refs
            .iter()
            .filter(|r| r.receiver_expr.as_deref() == Some(expected_receiver))
            .collect();
        let bare: Vec<_> = refs.iter().filter(|r| r.receiver_expr.is_none()).collect();

        assert_eq!(
            qualified.len(),
            1,
            "{path}: expected 1 qualified Name ref for {expected_receiver}.{member}, got {refs:#?}"
        );
        assert_eq!(
            qualified[0].access_mode,
            Some(AccessMode::Read),
            "{path}: expected Read access_mode for {expected_receiver}.{member}, got {:?}",
            qualified[0].access_mode
        );
        assert!(
            bare.is_empty(),
            "{path}: bare local `{member}` must stay shadowed, got {bare:#?}"
        );
    }
}

#[test]
fn kotlin_delegated_property_shadowed_member_read_is_extracted() {
    let source = concat!(
        "class MainViewModel { val state: String = \"\" }\n",
        "fun HomeScreen(vm: MainViewModel) {\n",
        "    val state by vm.state.collectAsState()\n",
        "    println(state)\n",
        "}\n",
    );
    let extraction = extract_file("Screens.kt", source);
    let refs = name_refs(&extraction, "state");
    assert_eq!(
        refs.len(),
        1,
        "expected only vm.state (bare local `state` shadowed), got {refs:#?}"
    );
    assert_eq!(refs[0].receiver_expr.as_deref(), Some("vm"));
    assert_eq!(refs[0].access_mode, Some(AccessMode::Read));
}

#[test]
fn shadowed_setter_writes_emit_qualified_write_references_across_languages() {
    for (path, source, member, expected_receiver, setter_suffix) in [
        (
            "Counter.kt",
            concat!(
                "class Counter {\n",
                "    var count: Int = 0\n",
                "    fun setCount(count: Int) {\n",
                "        this.count = count\n",
                "    }\n",
                "}\n",
            ),
            "count",
            "this",
            "setCount",
        ),
        (
            "counter.rs",
            concat!(
                "pub struct Counter { pub count: usize }\n",
                "impl Counter {\n",
                "    pub fn set_count(&mut self, count: usize) {\n",
                "        self.count = count;\n",
                "    }\n",
                "}\n",
            ),
            "count",
            "self",
            "set_count",
        ),
        (
            "counter.go",
            concat!(
                "package p\n",
                "type Counter struct { Count int }\n",
                "func (c *Counter) SetCount(Count int) {\n",
                "    c.Count = Count\n",
                "}\n",
            ),
            "Count",
            "c",
            "SetCount",
        ),
        (
            "counter.ts",
            concat!(
                "export class Counter {\n",
                "    count = 0;\n",
                "    setCount(count: number) {\n",
                "        this.count = count;\n",
                "    }\n",
                "}\n",
            ),
            "count",
            "this",
            "setCount",
        ),
        (
            "counter.py",
            concat!(
                "class Counter:\n",
                "    def set_count(self, v):\n",
                "        count = v\n",
                "        self.count = count\n",
            ),
            "count",
            "self",
            "set_count",
        ),
    ] {
        let extraction = extract_file(path, source);
        let refs: Vec<_> = name_refs(&extraction, member)
            .into_iter()
            .filter(|r| {
                r.enclosing_symbol
                    .as_deref()
                    .is_some_and(|sym| sym.ends_with(setter_suffix))
            })
            .collect();
        let qualified: Vec<_> = refs
            .iter()
            .filter(|r| r.receiver_expr.as_deref() == Some(expected_receiver))
            .collect();
        let bare: Vec<_> = refs.iter().filter(|r| r.receiver_expr.is_none()).collect();

        assert_eq!(
            qualified.len(),
            1,
            "{path}: expected 1 qualified write Name ref for {expected_receiver}.{member}, got {refs:#?}"
        );
        assert_eq!(
            qualified[0].access_mode,
            Some(AccessMode::Write),
            "{path}: expected Write access_mode for {expected_receiver}.{member}, got {:?}",
            qualified[0].access_mode
        );
        assert!(
            bare.is_empty(),
            "{path}: bare parameter `{member}` must stay shadowed, got {bare:#?}"
        );
    }
}

#[test]
fn bare_locals_stay_shadowed_and_method_calls_do_not_duplicate_name_refs() {
    let extraction = extract_file(
        "shadow.rs",
        concat!(
            "pub struct Vm;\n",
            "impl Vm { pub fn tick(&self) {} }\n",
            "pub fn run(vm: &Vm, tick: i32) -> i32 {\n",
            "    vm.tick();\n",
            "    tick + 1\n",
            "}\n",
        ),
    );
    let tick_names = name_refs(&extraction, "tick");
    assert!(
        tick_names.is_empty(),
        "qualified method call + bare local must not emit Name refs for `tick`: {tick_names:#?}"
    );
    let tick_calls: Vec<_> = extraction
        .references
        .iter()
        .filter(|r| r.kind == ReferenceKind::Call && r.name == "tick")
        .collect();
    assert_eq!(
        tick_calls.len(),
        1,
        "expected exactly 1 Call ref for `vm.tick()`, got {tick_calls:#?}"
    );
}
