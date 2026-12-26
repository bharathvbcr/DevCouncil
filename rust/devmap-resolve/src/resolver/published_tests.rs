//! A file-scoped index update against a cold index of the same tree.
//!
//! Every edit either answers as a cold index does, table for table, or is
//! refused. Which of the two is stated for each, so an edit that needs no full
//! index is not quietly given one.

use super::*;
use devmap_extract::extract_file;
use snapshot::DeltaIndexOutcome;

type Files = [(&'static str, &'static str)];

struct Edit {
    what: &'static str,
    path: &'static str,
    text: &'static str,
    by_delta: bool,
}

const fn full(what: &'static str, path: &'static str, text: &'static str) -> Edit {
    Edit {
        what,
        path,
        text,
        by_delta: false,
    }
}

const fn delta(what: &'static str, path: &'static str, text: &'static str) -> Edit {
    Edit {
        what,
        path,
        text,
        by_delta: true,
    }
}

fn indexed(corpus: &[Extraction]) -> Resolver {
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&ProjectManifests::default());
    resolver.index_extractions(corpus);
    resolver
}

fn resolved(resolver: &Resolver, corpus: &[Extraction]) -> (String, String) {
    let result = resolver
        .resolve_all_with_limits(corpus, crate::ResolutionLimits::default())
        .unwrap();
    (
        serde_json::to_string_pretty(&result.edges).unwrap(),
        serde_json::to_string_pretty(&result.unresolved).unwrap(),
    )
}

/// Apply `edits` in turn to `files`, by delta wherever one is accepted.
fn edits_equal_a_cold_index(files: &Files, edits: &[Edit]) {
    let mut corpus: Vec<Extraction> = files
        .iter()
        .map(|(path, text)| extract_file(path, text))
        .collect();
    corpus.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    let mut warm = indexed(&corpus);
    for edit in edits {
        let what = edit.what;
        let next = extract_file(edit.path, edit.text);
        let held = corpus
            .iter_mut()
            .find(|ext| ext.file_path == edit.path)
            .unwrap();
        let prior = std::mem::replace(held, next.clone());
        let outcome = warm.update_extractions_delta(&[next], &[prior], &[]);
        assert_eq!(
            matches!(outcome, DeltaIndexOutcome::Applied { .. }),
            edit.by_delta,
            "{what}: {outcome:?}"
        );
        let cold = indexed(&corpus);
        if !edit.by_delta {
            warm = cold;
            continue;
        }
        assert_eq!(
            warm.bucket_fingerprints_sorted(),
            cold.bucket_fingerprints_sorted(),
            "{what}: index tables"
        );
        assert!(
            warm.imported_names.is_superset(&cold.imported_names),
            "{what}: what the edited file imports was not recorded"
        );
        assert_eq!(
            resolved(&warm, &corpus),
            resolved(&cold, &corpus),
            "{what}: graph"
        );
    }
}

#[test]
fn a_python_package_that_republishes_names() {
    edits_equal_a_cold_index(
        &[
            ("p/a.py", "class A:\n    def run(self):\n        return 1\n\n\ndef helper():\n    return 2\n"),
            ("p/__init__.py", "from .a import A\n"),
            ("p/late.py", "LATE = 1\n"),
            ("app.py", "from p import A, helper, late\n\n\ndef f():\n    A().run()\n    helper()\n    late()\n"),
            ("star.py", "from p.a import *\n\n\ndef g():\n    helper()\n    added()\n"),
            ("lone.py", "def lone():\n    return 1\n"),
            ("c.py", "import os\n\n\ndef c():\n    return os.getcwd()\n"),
        ],
        &[
            full("lift one more", "p/__init__.py", "from .a import A, helper\n"),
            full("lift it renamed", "p/__init__.py", "from .a import A as B, helper\n"),
            full("a name of its submodule", "p/__init__.py", "from .a import A, helper\n\n\ndef late():\n    return 1\n"),
            full("lift nothing", "p/__init__.py", "X = 1\n"),
            delta("the body of a starred module", "p/a.py", "class A:\n    def run(self):\n        return 9\n\n\ndef helper():\n    return 3\n"),
            full("a name a star brings in", "p/a.py", "class A:\n    def run(self):\n        return 9\n\n\ndef helper():\n    return 3\n\n\ndef added():\n    return 1\n"),
            full("a function made a method", "p/a.py", "class A:\n    def run(self):\n        return 9\n\n    def helper(self):\n        return 3\n\n\ndef added():\n    return 1\n"),
            delta("a function no file imports", "lone.py", "def lone():\n    return two()\n\n\ndef two():\n    return 2\n"),
            delta("an import from inside the tree", "c.py", "from lone import two\n\n\ndef c():\n    return two()\n"),
            full("which is now asked for", "lone.py", "def lone():\n    return 1\n"),
            delta("an import nothing lifts, dropped", "c.py", "def c():\n    return 1\n"),
        ],
    );
}

#[test]
fn a_python_class_written_through_its_module() {
    let one = "class K:\n    def one(self):\n        return 1\n";
    edits_equal_a_cold_index(
        &[
            ("x.py", one),
            ("y.py", one),
            ("q/__init__.py", ""),
            ("q/m.py", "X = 1\n"),
            ("r.py", "X = 1\n"),
            (
                "use.py",
                "import r\nfrom q import m\n\n\ndef f(a: m.K, b: r.K):\n    a.go()\n    b.go()\n",
            ),
        ],
        &[
            full(
                "a third class, behind `from q import m`",
                "q/m.py",
                "class K:\n    def go(self):\n        return 1\n",
            ),
            full(
                "a fourth, behind `import r`",
                "r.py",
                "class K:\n    def go(self):\n        return 1\n",
            ),
            delta(
                "a function beside it",
                "r.py",
                "class K:\n    def go(self):\n        return 1\n\n\ndef more():\n    return 1\n",
            ),
        ],
    );
}

#[test]
fn a_type_name_that_stops_being_unique() {
    let engine = "class Engine:\n    def go(self):\n        return 1\n";
    let other = "class Engine:\n    def stop(self):\n        return 1\n";
    edits_equal_a_cold_index(
        &[
            ("a.py", engine),
            ("other.py", "X = 1\n"),
            ("third.py", "X = 1\n"),
            ("use.py", "def f():\n    y = Engine()\n    y.go()\n"),
        ],
        &[
            full("a second", "other.py", other),
            delta("a third", "third.py", other),
            delta("two again", "other.py", "X = 2\n"),
            full("one again", "third.py", "X = 2\n"),
        ],
    );
    edits_equal_a_cold_index(
        &[
            ("a.ts", "export class Engine { go() { return 1; } }\n"),
            ("other.ts", "export const x = 1;\n"),
            (
                "use.ts",
                "export function f() { const y = new Engine(); y.go(); }\n",
            ),
        ],
        &[
            full(
                "a second",
                "other.ts",
                "class Engine { stop() { return 1; } }\nexport const x = 1;\n",
            ),
            full("one again", "other.ts", "export const x = 1;\n"),
        ],
    );
}

#[test]
fn a_rust_item_a_child_module_globs_or_names() {
    edits_equal_a_cold_index(
        &[
            ("src/lib.rs", "pub mod m;\npub mod n;\n"),
            ("src/m.rs", "pub fn b() {}\nmod t;\n"),
            ("src/m/t.rs", "use super::*;\npub fn go() { a(); }\n"),
            ("src/n.rs", "fn p() {}\nmod u;\npub fn q() { p(); }\n"),
            (
                "src/n/u.rs",
                "use super::p;\nuse crate::m::Kind;\npub fn go() { p(); }\n",
            ),
        ],
        &[
            full(
                "private item under a glob",
                "src/m.rs",
                "pub fn b() {}\nfn a() {}\nmod t;\n",
            ),
            full(
                "its visibility",
                "src/m.rs",
                "pub fn b() {}\npub fn a() {}\nmod t;\n",
            ),
            delta(
                "its body",
                "src/m.rs",
                "pub fn b() { a(); }\npub fn a() {}\nmod t;\n",
            ),
            full("and away again", "src/m.rs", "pub fn b() {}\nmod t;\n"),
            delta(
                "private item no import names",
                "src/n.rs",
                "fn p() {}\nfn r() {}\nmod u;\npub fn q() { p(); r(); }\n",
            ),
            full(
                "private item an import names",
                "src/n.rs",
                "fn r() {}\nmod u;\npub fn q() { r(); }\n",
            ),
        ],
    );
}

#[test]
fn a_typescript_name_another_file_imports() {
    edits_equal_a_cold_index(
        &[
            ("m.ts", "export function b() { return 1; }\n"),
            ("user.ts", "import { a } from './m';\nexport function go() { return a.x(); }\n"),
            ("hop.ts", "export { late } from './deep';\n"),
            ("deep.ts", "const other = 1;\nexport function early() { return other; }\n"),
            ("end.ts", "import { late } from './hop';\nexport function run() { return late(); }\n"),
        ],
        &[
            delta("a constant nobody imports", "m.ts", "export function b() { return c; }\nconst c = 1;\n"),
            full("an unexported object they do", "m.ts", "export function b() { return 1; }\nconst a = { x() { return 1; } };\n"),
            full("what a re-export ends at", "deep.ts", "const other = 1;\nexport function early() { return other; }\nfunction late() { return 1; }\n"),
        ],
    );
}

/// The members of an object shape are evaluated when it is indexed, through
/// functions, values and imports of other files.
#[test]
fn a_typescript_declaration_an_object_shape_is_built_from() {
    edits_equal_a_cold_index(
        &[
            ("api.ts", "export type Api = { load: () => void };\nexport type Alt = { save: () => void };\n"),
            ("make.ts", "import { Api, Alt } from './api';\nexport function make(): Api { return null as any; }\nexport function idle() { return 1; }\n"),
            ("value.ts", "import { make } from './make';\nexport const held = make();\n"),
            ("shape.ts", "import { held } from './value';\nimport { make } from './make';\nfunction inner() { return 1; }\nexport function build() {\n  const own = make();\n  return { held, own, inner };\n}\n"),
            ("use.ts", "import { build } from './shape';\nexport function go() { const b = build(); b.held.load(); b.own.load(); b.inner(); }\n"),
        ],
        &[
            delta("a function it does not reach", "make.ts", "import { Api, Alt } from './api';\nexport function make(): Api { return null as any; }\nexport function idle() { return other(); }\nfunction other() { return 2; }\n"),
            full("the return type of a function it calls", "make.ts", "import { Api, Alt } from './api';\nexport function make(): Alt { return null as any; }\nexport function idle() { return 1; }\n"),
            full("where that type is imported from", "make.ts", "import { Alt } from './elsewhere';\nexport function make(): Alt { return null as any; }\nexport function idle() { return 1; }\n"),
            full("what a value it forwards is built by", "value.ts", "import { idle } from './make';\nexport const held = idle();\n"),
            full("a declaration of its own file", "shape.ts", "import { held } from './value';\nimport { make } from './make';\nexport function build() {\n  const own = make();\n  return { held, own, inner };\n}\n"),
        ],
    );
}

/// What a function returns matters to no other file's index entries while no
/// file declares an object shape. Where one does, a type it was missing does.
#[test]
fn a_return_type_is_published_to_object_shapes_alone() {
    let models =
        "export class Alpha { run() { return 1; } }\nexport class Beta { run() { return 2; } }\n";
    let make = |class: &str| -> &'static str {
        match class {
            "Alpha" => "import { Alpha, Beta } from './models';\nexport function make(): Alpha { return new Alpha(); }\n",
            _ => "import { Alpha, Beta } from './models';\nexport function make(): Beta { return new Beta(); }\n",
        }
    };
    edits_equal_a_cold_index(
        &[
            ("models.ts", models),
            ("factory.ts", make("Alpha")),
            ("caller.ts", "import { make } from './factory';\nexport function go() { const x = make(); return x.run(); }\n"),
        ],
        &[delta("another return type", "factory.ts", make("Beta"))],
    );
    edits_equal_a_cold_index(
        &[
            ("other.ts", "export const nothing = 1;\n"),
            ("make.ts", "export function make(): Api { return null as any; }\n"),
            ("shape.ts", "import { make } from './make';\nexport function build() {\n  const own = make();\n  return { own };\n}\n"),
            ("use.ts", "import { build } from './shape';\nexport function go() { const b = build(); b.own.load(); }\n"),
        ],
        &[full("the type a shape was missing", "other.ts", "export const nothing = 1;\ninterface Api { load(): void }\n")],
    );
}

/// A script that sources another binds every name the other declares when it is
/// itself indexed, so an edit that adds or drops one is refused while the file
/// is sourced and taken when nothing sources it.
#[test]
fn scripts_and_data_files_are_taken_by_name() {
    edits_equal_a_cold_index(
        &[
            ("lib.sh", "start() { echo hi; }\n"),
            ("run.sh", ". ./lib.sh\nstart\nstop\n"),
            ("alone.sh", "go() { echo go; }\ngo\n"),
            ("Lib.ps1", "function Start-It { Write-Host hi }\n"),
            ("Run.ps1", ". ./Lib.ps1\nStart-It\nStop-It\n"),
            ("README.md", "# Title\n\nSee [guide](docs/guide.md).\n"),
            ("docs/guide.md", "# Guide\n"),
            ("data.json", "{\"alpha\": 1}\n"),
            ("deploy.yaml", "name: demo\n"),
            ("settings.toml", "[demo]\nname = \"demo\"\n"),
            ("schema.sql", "CREATE TABLE a (id INTEGER);\n"),
            ("site.css", ".a { color: red; }\n"),
            (
                "main.tf",
                "variable \"region\" {}\noutput \"o\" { value = var.region }\n",
            ),
            (
                "api.proto",
                "syntax = \"proto3\";\nimport \"base.proto\";\nmessage A { B b = 1; }\n",
            ),
            (
                "base.proto",
                "syntax = \"proto3\";\nmessage B { string id = 1; }\n",
            ),
            (
                "page.ts",
                "import data from './data.json';\nexport function f() { return data.alpha; }\n",
            ),
        ],
        &[
            delta(
                "a comment in a sourced script",
                "lib.sh",
                "# lib\nstart() { echo hi; }\n",
            ),
            full(
                "a sourced script gains a function",
                "lib.sh",
                "start() { echo hi; }\nstop() { echo no; }\n",
            ),
            full(
                "a sourced script loses a function",
                "lib.sh",
                "start() { echo hi; }\n",
            ),
            delta(
                "a script nothing sources",
                "alone.sh",
                "go() { echo go; }\nstop() { go; }\nstop\n",
            ),
            full(
                "a sourced PowerShell script gains a function",
                "Lib.ps1",
                "function Start-It { Write-Host hi }\nfunction Stop-It { Write-Host no }\n",
            ),
            delta(
                "a heading and a link",
                "README.md",
                "# Title\n\nSee [guide](docs/guide.md).\n\n## Added\n\n[data](data.json)\n",
            ),
            delta("a JSON key", "data.json", "{\"alpha\": 1, \"beta\": 2}\n"),
            delta(
                "a YAML key",
                "deploy.yaml",
                "name: demo\njobs:\n  start: 1\n",
            ),
            delta(
                "a TOML table",
                "settings.toml",
                "[demo]\nname = \"demo\"\n\n[tool.other]\nx = 1\n",
            ),
            delta(
                "a SQL column",
                "schema.sql",
                "-- tables\nCREATE TABLE a (id INTEGER, n TEXT);\n",
            ),
            full(
                "a SQL table, the one type of its name",
                "schema.sql",
                "CREATE TABLE a (id INTEGER);\nCREATE TABLE b (id INTEGER REFERENCES a(id));\n",
            ),
            delta(
                "a CSS rule",
                "site.css",
                ".a { color: red; }\n#b { color: blue; }\n",
            ),
            delta(
                "a Terraform variable",
                "main.tf",
                "variable \"region\" {}\nvariable \"zone\" {}\noutput \"o\" { value = var.zone }\n",
            ),
            delta(
                "a protobuf field",
                "base.proto",
                "syntax = \"proto3\";\nmessage B { string id = 1; int32 n = 2; }\n",
            ),
            full(
                "a protobuf message, the one type of its name",
                "base.proto",
                "syntax = \"proto3\";\nmessage B { string id = 1; }\nmessage C { B b = 1; }\n",
            ),
        ],
    );
}

/// `export * from` publishes every name of the file it names and of no other,
/// so a barrel somewhere in the corpus does not decide for the rest.
#[test]
fn a_star_re_export_speaks_for_its_own_target() {
    edits_equal_a_cold_index(
        &[
            ("barrel.ts", "export * from './a';\n"),
            ("a.ts", "export function one() { return 1; }\n"),
            ("b.ts", "export function two() { return 2; }\n"),
            (
                "use.ts",
                "import { one, late } from './barrel';\nimport { two } from './b';\nexport function u() { return one() + two() + late(); }\n",
            ),
        ],
        &[
            delta(
                "a file no barrel names exports another function",
                "b.ts",
                "export function two() { return 2; }\nexport function three() { return 3; }\n",
            ),
            full(
                "an export takes the name of an import",
                "b.ts",
                "import { one } from './a';\nexport function two() { return one(); }\nexport { one };\n",
            ),
            full(
                "the barrel's target exports another function",
                "a.ts",
                "export function one() { return 1; }\nexport function late() { return 3; }\n",
            ),
        ],
    );
}

/// What a glob inside a block provides is held under where the glob is written,
/// so an edit above it in the same file moves the entry.
#[test]
fn a_rust_block_glob_moves_with_its_file() {
    edits_equal_a_cold_index(
        &[
            ("src/lib.rs", "mod kinds;\nmod user;\n"),
            ("src/kinds.rs", "pub enum Kind { A }\npub fn make() {}\n"),
            (
                "src/user.rs",
                "pub fn one() {\n    use crate::kinds::*;\n    make();\n}\npub fn make() {}\n",
            ),
        ],
        &[
            delta(
                "a comment above the glob",
                "src/user.rs",
                "// a longer first line\npub fn one() {\n    use crate::kinds::*;\n    make();\n}\npub fn make() {}\n",
            ),
            full(
                "the glob moves out of the block",
                "src/user.rs",
                "// a longer first line\nuse crate::kinds::*;\npub fn one() {\n    make();\n}\npub fn make() {}\n",
            ),
            full(
                "and back",
                "src/user.rs",
                "// a longer first line\npub fn one() {\n    use crate::kinds::*;\n    make();\n}\npub fn make() {}\n",
            ),
            delta(
                "a comment below it",
                "src/user.rs",
                "// a longer first line\npub fn one() {\n    use crate::kinds::*;\n    make();\n}\npub fn make() {}\n// end\n",
            ),
        ],
    );
}
