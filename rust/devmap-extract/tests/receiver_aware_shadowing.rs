//! Receiver-aware shadowing and member-access grammar audit tests.
//!
//! Covers:
//! - Qualified member reads and writes shadowed by same-named locals/parameters
//!   across Kotlin, Rust, Go, TypeScript, Python, Java, C, C++, and C#.
//! - Python `typed_parameter` bindings tracked in `scope_locals` without
//!   dropping type annotations or emitting stray bare `Name` references.
//! - C# `member_access_expression` emitting receiver-qualified `Name` references
//!   without ever emitting bare receiver-less `Name` references or polluting
//!   `scope_locals`.

use devmap_extract::extract_file;
use devmap_extract::model::{AccessMode, ExtractedReference, ReferenceKind};

fn member_refs<'a>(
    refs: &'a [ExtractedReference],
    name: &str,
    receiver: &str,
) -> Vec<&'a ExtractedReference> {
    refs.iter()
        .filter(|r| {
            r.kind == ReferenceKind::Name
                && r.name == name
                && r.receiver_expr.as_deref() == Some(receiver)
        })
        .collect()
}

fn bare_name_refs<'a>(refs: &'a [ExtractedReference], name: &str) -> Vec<&'a ExtractedReference> {
    refs.iter()
        .filter(|r| r.kind == ReferenceKind::Name && r.name == name && r.receiver_expr.is_none())
        .collect()
}

#[test]
fn shadowed_member_reads_and_writes_emit_across_all_audited_grammars() {
    struct Case {
        path: &'static str,
        source: &'static str,
        member: &'static str,
        receiver: &'static str,
        expect_write: bool,
        expect_read: bool,
    }

    let cases = [
        Case {
            path: "App.kt",
            source: concat!(
                "class Vm { var state: Int = 0 }\n",
                "fun render(vm: Vm, state: Int): Int {\n",
                "    vm.state = state\n",
                "    val cur = vm.state\n",
                "    return cur\n",
                "}\n",
            ),
            member: "state",
            receiver: "vm",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.rs",
            source: concat!(
                "struct Counter { count: i32 }\n",
                "impl Counter {\n",
                "    fn update(&mut self, count: i32) -> i32 {\n",
                "        self.count = count;\n",
                "        self.count\n",
                "    }\n",
                "}\n",
            ),
            member: "count",
            receiver: "self",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.go",
            source: concat!(
                "package p\n",
                "type Counter struct { count int }\n",
                "func (c *Counter) Update(count int) int {\n",
                "    c.count = count\n",
                "    return c.count\n",
                "}\n",
            ),
            member: "count",
            receiver: "c",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.ts",
            source: concat!(
                "class Counter {\n",
                "  count: number = 0;\n",
                "  update(count: number): number {\n",
                "    this.count = count;\n",
                "    return this.count;\n",
                "  }\n",
                "}\n",
            ),
            member: "count",
            receiver: "this",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.py",
            source: concat!(
                "class Counter:\n",
                "    def __init__(self):\n",
                "        self.count = 0\n",
                "    def update(self, count: int) -> int:\n",
                "        self.count = count\n",
                "        return self.count\n",
            ),
            member: "count",
            receiver: "self",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "Counter.java",
            source: concat!(
                "class Counter {\n",
                "    int count;\n",
                "    int update(int count) {\n",
                "        this.count = count;\n",
                "        return this.count;\n",
                "    }\n",
                "}\n",
            ),
            member: "count",
            receiver: "this",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.c",
            source: concat!(
                "struct Counter { int count; };\n",
                "int update(struct Counter *c, int count) {\n",
                "    c->count = count;\n",
                "    return c->count;\n",
                "}\n",
            ),
            member: "count",
            receiver: "c",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "counter.cpp",
            source: concat!(
                "class Counter {\n",
                "public:\n",
                "    int count;\n",
                "    int update(int count) {\n",
                "        this->count = count;\n",
                "        return this->count;\n",
                "    }\n",
                "};\n",
            ),
            member: "count",
            receiver: "this",
            expect_write: true,
            expect_read: true,
        },
        Case {
            path: "Counter.cs",
            source: concat!(
                "class Counter {\n",
                "    int count;\n",
                "    int Update(int count) {\n",
                "        this.count = count;\n",
                "        return this.count;\n",
                "    }\n",
                "}\n",
            ),
            member: "count",
            receiver: "this",
            expect_write: true,
            expect_read: true,
        },
    ];

    for case in cases {
        let ext = extract_file(case.path, case.source);
        let qualified = member_refs(&ext.references, case.member, case.receiver);
        assert!(
            !qualified.is_empty(),
            "{}: expected member references for `{}.{}` despite same-named local/param; got refs: {:?}",
            case.path,
            case.receiver,
            case.member,
            ext.references
        );
        if case.expect_write {
            assert!(
                qualified
                    .iter()
                    .any(|r| r.access_mode == Some(AccessMode::Write)),
                "{}: expected Write access_mode for `{}.{}`; got: {:?}",
                case.path,
                case.receiver,
                case.member,
                qualified
            );
        }
        if case.expect_read {
            assert!(
                qualified
                    .iter()
                    .any(|r| r.access_mode == Some(AccessMode::Read)),
                "{}: expected Read access_mode for `{}.{}`; got: {:?}",
                case.path,
                case.receiver,
                case.member,
                qualified
            );
        }
        let bare = bare_name_refs(&ext.references, case.member);
        assert!(
            bare.is_empty(),
            "{}: bare local `{}` should remain shadowed; got unexpected bare Name refs: {:?}",
            case.path,
            case.member,
            bare
        );
    }
}

#[test]
fn python_typed_parameter_shadows_bare_uses_and_keeps_type_and_member_write() {
    let source = concat!(
        "class Delta:\n",
        "    pass\n",
        "\n",
        "class Counter:\n",
        "    def __init__(self):\n",
        "        self.count = 0\n",
        "    def set_count(self, count: Delta):\n",
        "        self.count = count\n",
        "        return count\n",
    );
    let ext = extract_file("svc/counter.py", source);

    let writes = member_refs(&ext.references, "count", "self");
    assert!(
        writes
            .iter()
            .any(|r| r.access_mode == Some(AccessMode::Write)),
        "expected self.count Write reference; got: {:?}",
        ext.references
    );

    let bare = bare_name_refs(&ext.references, "count");
    assert!(
        bare.is_empty(),
        "typed parameter `count: Delta` must shadow bare `count` uses and emit no stray bare Name refs; got: {:?}",
        bare
    );

    assert!(
        ext.references
            .iter()
            .any(|r| r.name == "Delta" && r.kind == ReferenceKind::Type),
        "type annotation `Delta` must remain a Type reference; got: {:?}",
        ext.references
    );

    assert!(
        ext.scope_locals
            .iter()
            .any(|(scope, local)| scope == "svc/counter.py::Counter.set_count" && local == "count"),
        "expected `count` in scope_locals for Counter.set_count; got: {:?}",
        ext.scope_locals
    );
}

#[test]
fn csharp_member_access_never_emits_bare_name_or_pollutes_scope_locals() {
    let source = concat!(
        "class Formatter {\n",
        "    string Format(string s) => s;\n",
        "    string Run(Formatter other, Formatter maybe, string label) {\n",
        "        var a = other.Tag;\n",
        "        var b = maybe?.Format;\n",
        "        return label;\n",
        "    }\n",
        "}\n",
    );
    let ext = extract_file("Formatter.cs", source);

    // `other.Tag` carries receiver `other`.
    let tag_refs = member_refs(&ext.references, "Tag", "other");
    assert_eq!(
        tag_refs.len(),
        1,
        "expected one receiver-qualified ref for other.Tag; got: {:?}",
        ext.references
    );
    // `maybe?.Format` (`member_binding_expression`) has no receiver and must NOT emit a bare Name.
    let bare_format = bare_name_refs(&ext.references, "Format");
    assert!(
        bare_format.is_empty(),
        "member_binding_expression must not emit a bare Name ref; got: {:?}",
        bare_format
    );
    // Neither `Tag` nor `Format` may be treated as a local variable declaration.
    assert!(
        !ext.scope_locals
            .iter()
            .any(|(_, local)| local == "Tag" || local == "Format"),
        "member access names must not pollute scope_locals; got: {:?}",
        ext.scope_locals
    );
}
