//! Field symbol emission (`SymbolKind::Field`) and private module-level
//! `SymbolKind::Variable` retention across Rust, Go, TypeScript/TSX, and Python.

use devmap_extract::extract_file;
use devmap_extract::model::{ReferenceKind, SymbolKind, MEMBER_FIELD_SIGNATURE};

#[test]
fn rust_fields_and_private_globals_emit_with_visibility_and_refs() {
    let src = r#"
pub struct Config {
    pub timeout: u64,
    retries: usize,
}

pub enum Mode {
    Active { flag: bool },
}

pub struct Recorder {
    attended: bool,
}

impl Recorder {
    pub fn attended(&self) -> bool {
        self.attended
    }
}

static INTERNAL_COUNT: u32 = 0;
const SECRET_LIMIT: usize = 42;
const _: () = ();

fn read_state() -> usize {
    let _ = INTERNAL_COUNT;
    SECRET_LIMIT
}
"#;
    let ext = extract_file("src/config.rs", src);

    let fields: Vec<(&str, &str, Option<&str>, bool, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| {
            (
                s.name.as_str(),
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.is_member_property(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            (
                "timeout",
                "src/config.rs::Config.timeout",
                Some("src/config.rs::Config"),
                true,
                true
            ),
            (
                "retries",
                "src/config.rs::Config.retries",
                Some("src/config.rs::Config"),
                false,
                true
            ),
            (
                "attended",
                "src/config.rs::Recorder.attended#field",
                Some("src/config.rs::Recorder"),
                false,
                true
            ),
        ],
        "struct fields emitted with accurate visibility, enum variant fields excluded, method-colliding field disambiguated"
    );

    let vars: Vec<(&str, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Variable)
        .map(|s| (s.name.as_str(), s.is_exported))
        .collect();
    assert_eq!(
        vars,
        vec![("INTERNAL_COUNT", false), ("SECRET_LIMIT", false)],
        "private Rust static/const retained with is_exported = false; blank `_` excluded"
    );

    // Private globals are not shadowed as locals, so Name refs are emitted.
    assert!(ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "INTERNAL_COUNT"));
    assert!(ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "SECRET_LIMIT"));
}

#[test]
fn go_fields_multi_name_and_unexported_globals_emit_accurately() {
    let src = r#"package store

type Base struct{}

type Server struct {
	Base
	Host, Port string
	retries    int
}

var _ = 0
var internalState = 1
const maxAttempts = 3

func readState() int {
	return internalState + maxAttempts
}
"#;
    let ext = extract_file("store/server.go", src);

    let fields: Vec<_> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| {
            (
                s.name.as_str(),
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.signature.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            (
                "Host",
                "store/server.go::Server.Host",
                Some("store/server.go::Server"),
                true,
                Some(MEMBER_FIELD_SIGNATURE)
            ),
            (
                "Port",
                "store/server.go::Server.Port",
                Some("store/server.go::Server"),
                true,
                Some(MEMBER_FIELD_SIGNATURE)
            ),
            (
                "retries",
                "store/server.go::Server.retries",
                Some("store/server.go::Server"),
                false,
                Some(MEMBER_FIELD_SIGNATURE)
            ),
        ],
        "multi-name Go fields emitted with per-name visibility; embedded Base skipped"
    );

    let vars: Vec<(&str, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Variable)
        .map(|s| (s.name.as_str(), s.is_exported))
        .collect();
    assert_eq!(
        vars,
        vec![("internalState", false), ("maxAttempts", false)],
        "unexported Go var/const retained; blank `_` skipped"
    );

    assert!(ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "internalState"));
    assert!(ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "maxAttempts"));
}

#[test]
fn typescript_and_tsx_fields_and_private_globals_emit_accurately() {
    let src = r#"
export interface Spec {
    id: string;
    opts: { nested: number };
}

interface InternalSpec {
    token: string;
}

export class Client {
    public host: string = "localhost";
    private secret: string = "x";
    protected retries: number = 3;
    #pin: number = 1234;
    handler = () => this.host;
}

class Hidden {
    value: number = 0;
}

let moduleCounter = 0;
export const PUBLIC_TAG = "v1";

export function bump(): number {
    moduleCounter += 1;
    return moduleCounter;
}
"#;
    let ext = extract_file("src/client.tsx", src);

    let fields: Vec<(&str, &str, Option<&str>, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| {
            (
                s.name.as_str(),
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            ("id", "src/client.tsx::Spec.id", Some("src/client.tsx::Spec"), true),
            ("opts", "src/client.tsx::Spec.opts", Some("src/client.tsx::Spec"), true),
            ("token", "src/client.tsx::InternalSpec.token", Some("src/client.tsx::InternalSpec"), false),
            ("host", "src/client.tsx::Client.host", Some("src/client.tsx::Client"), true),
            ("secret", "src/client.tsx::Client.secret", Some("src/client.tsx::Client"), false),
            ("retries", "src/client.tsx::Client.retries", Some("src/client.tsx::Client"), false),
            ("#pin", "src/client.tsx::Client.#pin", Some("src/client.tsx::Client"), false),
            ("value", "src/client.tsx::Hidden.value", Some("src/client.tsx::Hidden"), false),
        ],
        "class fields and interface property signatures emitted; nested object-type property and arrow-function method excluded"
    );
    assert!(ext
        .symbols
        .iter()
        .any(|s| s.kind == SymbolKind::Method
            && s.qualified_name == "src/client.tsx::Client.handler"));

    let vars: Vec<(&str, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Variable)
        .map(|s| (s.name.as_str(), s.is_exported))
        .collect();
    assert_eq!(
        vars,
        vec![("moduleCounter", false), ("PUBLIC_TAG", true)],
        "private TS module let retained with is_exported = false"
    );
    assert!(ext
        .references
        .iter()
        .any(|r| r.kind == ReferenceKind::Name && r.name == "moduleCounter"));
}

#[test]
fn python_class_fields_deduplicate_repeated_self_assignments() {
    let src = r#"
class Worker:
    default_timeout: int = 30
    _internal_flag = False

    def __init__(self):
        self.count = 0
        self._secret = "tok"

    def reset(self):
        self.count = 0
        self.count = 1
"#;
    let ext = extract_file("worker.py", src);

    let fields: Vec<(&str, &str, Option<&str>, bool, bool)> = ext
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Field)
        .map(|s| {
            (
                s.name.as_str(),
                s.qualified_name.as_str(),
                s.parent_symbol.as_deref(),
                s.is_exported,
                s.is_member_property(),
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            (
                "default_timeout",
                "worker.py::Worker.default_timeout",
                Some("worker.py::Worker"),
                true,
                true
            ),
            (
                "_internal_flag",
                "worker.py::Worker._internal_flag",
                Some("worker.py::Worker"),
                false,
                true
            ),
            (
                "count",
                "worker.py::Worker.count",
                Some("worker.py::Worker"),
                true,
                true
            ),
            (
                "_secret",
                "worker.py::Worker._secret",
                Some("worker.py::Worker"),
                false,
                true
            ),
        ],
        "Python class-body and self. assignments emit deduplicated Field symbols with underscore visibility"
    );
}
