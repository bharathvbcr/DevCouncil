//! Dedicated per-language `SymbolKind::Field` extraction and retained private
//! module-level `SymbolKind::Variable` bindings.

use devmap_extract::extract_file;
use devmap_extract::model::{
    ExtractedSymbol, ReferenceKind, SymbolKind, GO_EMBEDDED_FIELD, GO_TAGGED_FIELD,
    PYTHON_DATACLASS_FIELD, RUST_DERIVED_FIELD,
};

fn fields(path: &str, src: &str) -> Vec<ExtractedSymbol> {
    extract_file(path, src)
        .symbols
        .into_iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .collect()
}

#[test]
fn rust_struct_enum_and_union_fields_are_extracted_with_visibility_and_derive_markers() {
    let src = r#"
#[derive(Debug, Clone)]
struct Derived {
    pub shown: i32,
    hidden: String,
}

pub enum Packet {
    Data {
        payload: Vec<u8>,
        seq: u64,
    },
    Empty,
}

pub union RawWord {
    pub bits: u64,
    bytes: [u8; 8],
}
"#;
    let syms = fields("src/lib.rs", src);
    let summary: Vec<(&str, Option<&str>, bool, Option<&str>)> = syms
        .iter()
        .map(|s| {
            (
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.signature.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "src/lib.rs::Derived.shown",
                Some("src/lib.rs::Derived"),
                true,
                Some(RUST_DERIVED_FIELD),
            ),
            (
                "src/lib.rs::Derived.hidden",
                Some("src/lib.rs::Derived"),
                false,
                Some(RUST_DERIVED_FIELD),
            ),
            (
                "src/lib.rs::Packet.payload",
                Some("src/lib.rs::Packet"),
                true,
                None,
            ),
            (
                "src/lib.rs::Packet.seq",
                Some("src/lib.rs::Packet"),
                true,
                None,
            ),
            (
                "src/lib.rs::RawWord.bits",
                Some("src/lib.rs::RawWord"),
                true,
                None,
            ),
            (
                "src/lib.rs::RawWord.bytes",
                Some("src/lib.rs::RawWord"),
                false,
                None,
            ),
        ]
    );
}

#[test]
fn a_rust_union_emits_a_struct_symbol_that_parents_its_fields() {
    let src = "pub union RawWord {\n    pub bits: u64,\n    bytes: [u8; 8],\n}\n";
    let symbols = extract_file("src/lib.rs", src).symbols;
    let union = symbols
        .iter()
        .find(|s| s.qualified_name == "src/lib.rs::RawWord")
        .expect("the union itself is a symbol");
    assert_eq!(union.kind, SymbolKind::Struct);
    assert!(union.is_exported);
    let parents: Vec<Option<&str>> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| s.parent_symbol.as_deref())
        .collect();
    assert_eq!(parents, vec![Some("src/lib.rs::RawWord"); 2]);
}

#[test]
fn go_multi_name_embedded_and_tagged_fields_are_extracted() {
    let src = r#"package p

type Base struct{}
type Generic[T any] struct{}

type Service struct {
    a, b int
    Tagged string `json:"tagged"`
    Base
    *Base
    pkg.Remote
    *pkg.PtrRemote
    Generic[int]
}
"#;
    let syms = fields("p/svc.go", src);
    let summary: Vec<(&str, Option<&str>, bool, Option<&str>)> = syms
        .iter()
        .map(|s| {
            (
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.signature.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "p/svc.go::Service.a",
                Some("p/svc.go::Service"),
                false,
                None
            ),
            (
                "p/svc.go::Service.b",
                Some("p/svc.go::Service"),
                false,
                None
            ),
            (
                "p/svc.go::Service.Tagged",
                Some("p/svc.go::Service"),
                true,
                Some(GO_TAGGED_FIELD),
            ),
            (
                "p/svc.go::Service.Base",
                Some("p/svc.go::Service"),
                true,
                Some(GO_EMBEDDED_FIELD),
            ),
            (
                "p/svc.go::Service.Remote",
                Some("p/svc.go::Service"),
                true,
                Some(GO_EMBEDDED_FIELD),
            ),
            (
                "p/svc.go::Service.PtrRemote",
                Some("p/svc.go::Service"),
                true,
                Some(GO_EMBEDDED_FIELD),
            ),
            (
                "p/svc.go::Service.Generic",
                Some("p/svc.go::Service"),
                true,
                Some(GO_EMBEDDED_FIELD),
            ),
        ]
    );
}

#[test]
fn typescript_class_interface_and_constructor_parameter_properties_are_extracted() {
    let src = r#"
export interface Config {
    readonly host: string;
    port?: number;
}

export class Worker {
    untyped = 1;
    public label: string = "ok";
    private secret = 42;
    protected guard: boolean = true;

    constructor(
        public id: number,
        private token: string,
        readonly tag: string,
        plainParam: number,
    ) {}
}
"#;
    let syms = fields("src/worker.ts", src);
    let summary: Vec<(&str, Option<&str>, bool)> = syms
        .iter()
        .map(|s| {
            (
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "src/worker.ts::Config.host",
                Some("src/worker.ts::Config"),
                true
            ),
            (
                "src/worker.ts::Config.port",
                Some("src/worker.ts::Config"),
                true
            ),
            (
                "src/worker.ts::Worker.untyped",
                Some("src/worker.ts::Worker"),
                true
            ),
            (
                "src/worker.ts::Worker.label",
                Some("src/worker.ts::Worker"),
                true
            ),
            (
                "src/worker.ts::Worker.secret",
                Some("src/worker.ts::Worker"),
                false
            ),
            (
                "src/worker.ts::Worker.guard",
                Some("src/worker.ts::Worker"),
                false
            ),
            (
                "src/worker.ts::Worker.id",
                Some("src/worker.ts::Worker"),
                true
            ),
            (
                "src/worker.ts::Worker.token",
                Some("src/worker.ts::Worker"),
                false
            ),
            (
                "src/worker.ts::Worker.tag",
                Some("src/worker.ts::Worker"),
                true
            ),
        ]
    );
}

#[test]
fn python_class_attrs_dataclass_slots_and_self_attrs_are_extracted_and_deduplicated() {
    let src = r#"
from dataclasses import dataclass

@dataclass
class Point:
    x: int
    _internal: str = ""

class Slotted:
    __slots__ = ("alpha", "_beta")
    kind = "slotted"

    def __init__(self):
        self.alpha = 1
        self.runtime = 2

    def update(self):
        self.runtime = 3
"#;
    let syms = fields("pkg/models.py", src);
    let summary: Vec<(&str, Option<&str>, bool, Option<&str>)> = syms
        .iter()
        .map(|s| {
            (
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.signature.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "pkg/models.py::Point.x",
                Some("pkg/models.py::Point"),
                false,
                Some(PYTHON_DATACLASS_FIELD),
            ),
            (
                "pkg/models.py::Point._internal",
                Some("pkg/models.py::Point"),
                false,
                Some(PYTHON_DATACLASS_FIELD),
            ),
            (
                "pkg/models.py::Slotted.alpha",
                Some("pkg/models.py::Slotted"),
                false,
                None,
            ),
            (
                "pkg/models.py::Slotted._beta",
                Some("pkg/models.py::Slotted"),
                false,
                None,
            ),
            (
                "pkg/models.py::Slotted.kind",
                Some("pkg/models.py::Slotted"),
                false,
                None,
            ),
            (
                "pkg/models.py::Slotted.runtime",
                Some("pkg/models.py::Slotted"),
                false,
                None,
            ),
        ]
    );
}

#[test]
fn private_module_globals_stay_visible_to_name_references_across_rust_go_and_ts() {
    let rs = extract_file(
        "src/cfg.rs",
        "const SECRET: u32 = 7;\nfn read() -> u32 { SECRET }\n",
    );
    assert!(rs
        .symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Variable && s.name == "SECRET" && !s.is_exported));
    assert!(rs
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "SECRET"));

    let go = extract_file(
        "p/cfg.go",
        "package p\nconst secret = 7\nfunc read() int { return secret }\n",
    );
    assert!(go
        .symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Variable && s.name == "secret" && !s.is_exported));
    assert!(go
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "secret"));

    let ts = extract_file(
        "src/cfg.ts",
        "const secret = 7;\nexport function read(): number { return secret; }\n",
    );
    assert!(ts
        .symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Variable && s.name == "secret" && !s.is_exported));
    assert!(ts
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "secret"));
}
