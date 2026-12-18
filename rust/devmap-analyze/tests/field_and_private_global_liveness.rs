//! Targeted liveness exemptions for `SymbolKind::Field` and dead-code reporting
//! for private module-level `SymbolKind::Variable` symbols.

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;

fn dead_names(files: &[(&str, &str)]) -> Vec<String> {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve_all");
    let analysis = analyze(&extractions, &resolution);
    analysis
        .dead_symbols
        .into_iter()
        .filter(|d| !d.is_exempt)
        .map(|d| format!("{}::{}", d.file_path, d.symbol_name))
        .collect()
}

#[test]
fn exempt_fields_are_not_reported_dead_while_private_plain_unused_fields_and_globals_are() {
    let rs_dead = dead_names(&[(
        "src/lib.rs",
        r#"
pub struct ExportedOwner {
    pub public_field: i32,
    private_on_pub: i32,
}

#[derive(Debug)]
struct DerivedPrivate {
    derived_field: i32,
}

struct PlainPrivate {
    used_field: i32,
    unused_field: i32,
}

const USED_PRIV: i32 = 1;
const UNUSED_PRIV: i32 = 2;

pub fn entry() -> i32 {
    let _d = DerivedPrivate { derived_field: 0 };
    let p = PlainPrivate { used_field: USED_PRIV, unused_field: 0 };
    p.used_field
}
"#,
    )]);
    assert!(
        !rs_dead
            .iter()
            .any(|n| n.ends_with("ExportedOwner.public_field")
                || n.ends_with("ExportedOwner.private_on_pub")),
        "fields on exported Rust structs are exempt: {rs_dead:?}"
    );
    assert!(
        !rs_dead
            .iter()
            .any(|n| n.ends_with("DerivedPrivate.derived_field")),
        "fields on #[derive(...)] Rust structs are exempt: {rs_dead:?}"
    );
    assert!(
        !rs_dead
            .iter()
            .any(|n| n.ends_with("PlainPrivate.used_field")),
        "read field on private struct is live: {rs_dead:?}"
    );
    assert!(
        rs_dead
            .iter()
            .any(|n| n.ends_with("PlainPrivate.unused_field")),
        "unread field on plain private struct is dead: {rs_dead:?}"
    );
    assert!(
        !rs_dead.iter().any(|n| n.ends_with("::USED_PRIV")),
        "referenced private Rust const is live: {rs_dead:?}"
    );
    assert!(
        rs_dead.iter().any(|n| n.ends_with("::UNUSED_PRIV")),
        "unreferenced private Rust const is dead: {rs_dead:?}"
    );
}

#[test]
fn go_tagged_and_embedded_fields_are_exempt_while_private_unused_vars_are_dead() {
    let go_dead = dead_names(&[(
        "p/svc.go",
        r#"package p

type Base struct{}

type Exported struct {
    Name string
}

type privateDto struct {
    Tagged string `json:"tagged"`
    Base
    unusedPlain int
}

const usedPriv = 1
const unusedPriv = 2

func Entry() int {
    _ = privateDto{}
    return usedPriv
}
"#,
    )]);
    assert!(
        !go_dead.iter().any(|n| n.ends_with("Exported.Name")),
        "fields on exported Go struct are exempt: {go_dead:?}"
    );
    assert!(
        !go_dead.iter().any(|n| n.ends_with("privateDto.Tagged")),
        "tag-bearing Go field is exempt: {go_dead:?}"
    );
    assert!(
        !go_dead.iter().any(|n| n.ends_with("privateDto.Base")),
        "embedded Go struct field is exempt: {go_dead:?}"
    );
    assert!(
        go_dead
            .iter()
            .any(|n| n.ends_with("privateDto.unusedPlain")),
        "plain unread field on private Go struct is dead: {go_dead:?}"
    );
    assert!(
        !go_dead.iter().any(|n| n.ends_with("::usedPriv")),
        "referenced private Go const is live: {go_dead:?}"
    );
    assert!(
        go_dead.iter().any(|n| n.ends_with("::unusedPriv")),
        "unreferenced private Go const is dead: {go_dead:?}"
    );
}

#[test]
fn python_dataclass_and_base_inheriting_fields_are_exempt_and_ts_private_vars_are_checked() {
    let py_dead = dead_names(&[(
        "app.py",
        r#"
from dataclasses import dataclass

@dataclass
class Record:
    field_a: int

class Base:
    pass

class Sub(Base):
    inherited_cls_field = 1

class Plain:
    unused_attr = 2
"#,
    )]);
    assert!(
        !py_dead.iter().any(|n| n.ends_with("Record.field_a")),
        "@dataclass fields are exempt: {py_dead:?}"
    );
    assert!(
        !py_dead
            .iter()
            .any(|n| n.ends_with("Sub.inherited_cls_field")),
        "fields on Python classes with a base class are exempt: {py_dead:?}"
    );
    assert!(
        py_dead.iter().any(|n| n.ends_with("Plain.unused_attr")),
        "unread field on plain Python class is dead: {py_dead:?}"
    );

    let ts_dead = dead_names(&[(
        "src/app.ts",
        r#"
export class PublicBox {
    publicField = 1;
}

const usedConst = 10;
const unusedConst = 20;

export function run(): number {
    return usedConst;
}
"#,
    )]);
    assert!(
        !ts_dead.iter().any(|n| n.ends_with("PublicBox.publicField")),
        "fields on exported TS classes are exempt: {ts_dead:?}"
    );
    assert!(
        !ts_dead.iter().any(|n| n.ends_with("::usedConst")),
        "referenced private TS const is live: {ts_dead:?}"
    );
    assert!(
        ts_dead.iter().any(|n| n.ends_with("::unusedConst")),
        "unreferenced private TS const is dead: {ts_dead:?}"
    );
}

#[test]
fn ts_structural_type_alias_and_interface_properties_are_exempt_while_private_class_fields_are_checked(
) {
    let ts_dead = dead_names(&[(
        "src/auth.tsx",
        r#"
type Auth = { user: string; signOut: () => void };
interface LocalShape { label: string }
class PrivateBox {
    private unread = 1;
    private read = 2;
    get(): number { return this.read; }
}
export function useAuth(): Auth {
    const _b = new PrivateBox();
    const _n = _b.get();
    const _s: LocalShape = { label: "ok" };
    return { user: String(_n), signOut: () => {} };
}
"#,
    )]);
    assert!(
        !ts_dead
            .iter()
            .any(|n| n.ends_with("Auth.user") || n.ends_with("Auth.signOut")),
        "object type alias properties are structural contracts and must be exempt: {ts_dead:?}"
    );
    assert!(
        !ts_dead.iter().any(|n| n.ends_with("LocalShape.label")),
        "interface properties are structural contracts and must be exempt: {ts_dead:?}"
    );
    assert!(
        ts_dead.iter().any(|n| n.ends_with("PrivateBox.unread")),
        "unread private TS class field remains dead: {ts_dead:?}"
    );
    assert!(
        !ts_dead.iter().any(|n| n.ends_with("PrivateBox.read")),
        "read private TS class field is live: {ts_dead:?}"
    );
}
